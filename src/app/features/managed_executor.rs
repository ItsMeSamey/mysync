//! One owned future per admitted managed job. The shell must await it through
//! pause/logout/close; no detached worker or cancellation-as-cleanup path exists.
use super::{
    managed_registry::{PendingApproval, Registry, RegistryData, StoredAttachment},
    managed_state::{
        Action, Attachment, Completion, LocalRunReport, PeerAction, PeerBinding, PeerCandidate,
        PeerResult, Snapshot, Ticket, report_request_matches,
    },
    managed_store::{StoreId, store_path},
    managed_transport::CycleTransport,
};
use centeral::service::{
    ManagedSyncController, ManagedSyncCursor, ManagedSyncLease, ManagedSyncRecovery,
};
use centeral_sdk::{
    managed_sync::{ManagedSyncMode, ManagedSyncRequestRecord, ManagedSyncStatus},
    protocol::Response,
};
use centeralsync_core::{
    ManagedExistingEngine, ManagedLocalClosure, ManagedRecoveryAuthority, ManagedRecoveryBinding,
    RootProof, SyncMode,
};
use std::{path::PathBuf, sync::Arc};

/// The main Files owner supplies a freshly reconciled set of all known native
/// active AND pending roots, while its own mutations are held by the shared job
/// admission. This does not exclude uncooperative standalone/private-store jobs.
#[derive(Clone, Debug)]
pub enum KnownNativeRoots {
    Available(Vec<PathBuf>),
    Unavailable(String),
}
impl KnownNativeRoots {
    fn paths(&self) -> Result<&[PathBuf], String> {
        match self {
            Self::Available(paths) => Ok(paths),
            Self::Unavailable(error) => {
                Err(format!("Native folder ownership is unavailable: {error}"))
            }
        }
    }
}

pub async fn execute(
    controller: ManagedSyncController,
    ticket: Ticket,
    native: KnownNativeRoots,
) -> Completion {
    let operation = execute_inner(&controller, &ticket, &native).await;
    let mut expected_reports = Vec::new();
    let mut snapshot = match list_requests(&controller, &ticket.context.account_id).await {
        Ok(requests) => Registry::open(&ticket.context.config_dir).and_then(|registry| {
            let mut data = registry.load()?;
            reconcile_status(&registry, &mut data, &requests, &ticket.context.account_id)?;
            expected_reports = local_report_requests(&data, &requests, &ticket.context.account_id);
            Ok(Snapshot {
                local_reports: Vec::new(),
                account_id: ticket.context.account_id.clone(),
                attachments: data
                    .records
                    .into_iter()
                    .filter(|r| r.view.account_id == ticket.context.account_id)
                    .map(|r| r.view)
                    .collect(),
                requests,
                pending_approvals: data
                    .approvals
                    .into_iter()
                    .filter(|p| {
                        p.review.request.intent.expected_account == ticket.context.account_id
                    })
                    .collect(),
            })
        }),
        Err(error) => Err(error),
    };
    if let Ok(snapshot) = &mut snapshot {
        // Same serialized job, no additional timer/task, filesystem read or
        // executor lease. Observation failure does not change the data outcome.
        for page in expected_reports.chunks(64) {
            let statuses = controller
                .local_run_statuses(page)
                .await
                .unwrap_or_else(|_| {
                    vec![centeral::service::ManagedLocalRunStatus::Unknown; page.len()]
                });
            if statuses.len() != page.len() {
                continue;
            }
            let captured_at = std::time::Instant::now();
            snapshot
                .local_reports
                .extend(page.iter().cloned().zip(statuses).map(|(request, status)| {
                    LocalRunReport {
                        request,
                        status,
                        captured_at,
                    }
                }));
        }
    }
    Completion {
        peer: None,
        ticket,
        operation,
        snapshot,
    }
}

/// One read-only observation through the same retained task/ticket as data work.
/// Cancellation drops only this query future, retiring its nonce; an already
/// committed frame cannot be unsent. Finished still returns through normal ownership.
/// The whole observation, including approval/inventory reads, has one ten-second
/// deadline; the backend query retains its own absolute deadline within it.
/// Synchronous local reads cannot be preempted, so elapsed results are rejected
/// again after the read/query returns; this is not an interruptible-IO guarantee.
pub async fn execute_peer(
    controller: ManagedSyncController,
    ticket: Ticket,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Completion {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let already_cancelled = *cancel.borrow();
    let result = if already_cancelled {
        PeerResult::Cancelled
    } else {
        tokio::select! {
            biased;
            _ = async { loop {
                let requested = *cancel.borrow();
                if requested { break; }
                if cancel.changed().await.is_err() { break; }
            } } => PeerResult::Cancelled,
            result = tokio::time::timeout_at(deadline, peer_observation(&controller, &ticket)) =>
                result.ok().and_then(Result::ok).unwrap_or(PeerResult::Unavailable),
        }
    };
    let result =
        if tokio::time::Instant::now() >= deadline && !matches!(&result, PeerResult::Cancelled) {
            PeerResult::Unavailable
        } else {
            result
        };
    Completion {
        ticket,
        peer: Some(result),
        operation: Ok("Device report observation finished".into()),
        // This independent read did not replace the registry/local-run snapshot.
        snapshot: Err("Device reports do not refresh local folder state".into()),
    }
}

async fn verify_peer_binding(
    controller: &ManagedSyncController,
    binding: &PeerBinding,
) -> Result<(), String> {
    let data = Registry::observe_existing(&binding.context.config_dir)?;
    if data
        .records
        .iter()
        .filter(|record| {
            record.view == binding.attachment
                && record.approval == binding.request
                && report_request_matches(&record.view, &binding.request)
        })
        .count()
        != 1
    {
        return Err("Folder approval changed".into());
    }
    let requests = list_requests(controller, &binding.context.account_id).await?;
    if requests
        .iter()
        .filter(|request| *request == &binding.request)
        .count()
        != 1
        || binding.request.intent.expected_account != binding.context.account_id
        || centeral_sdk::folder_run::FolderRunBundle::from_resources(
            &binding.request.app_id,
            binding.request.intent.descriptor.set_id(),
            &binding.request.intent.expected_bundle,
        )
        .as_ref()
            != Some(&binding.bundle)
    {
        return Err("Folder approval changed".into());
    }
    Ok(())
}

async fn peer_observation(
    controller: &ManagedSyncController,
    ticket: &Ticket,
) -> Result<PeerResult, String> {
    let Action::Peer(action) = &ticket.action else {
        return Err("Not a device report".into());
    };
    let (binding, _) = action.binding().ok_or("Not a device report query")?;
    if binding.context != ticket.context {
        return Err("Device report context changed".into());
    }
    verify_peer_binding(controller, binding).await?;
    let result = match action {
        PeerAction::Inventory { .. } => {
            let client = centeral_sdk::Client::from_pinned_endpoint(
                binding.request.app_id.clone(),
                ticket.context.endpoint.clone(),
            )
            .map_err(|_| "The current Provider is unavailable")?;
            if client
                .identity()
                .await
                .map_err(|_| "Account is unavailable")?
                .0
                != ticket.context.account_id
            {
                return Err("Device report account changed".into());
            }
            let metrics = client
                .connection_metrics()
                .await
                .map_err(|_| "Devices are unavailable")?;
            let devices = client
                .devices()
                .await
                .map_err(|_| "Device names are unavailable")?;
            let people = client
                .people()
                .await
                .map_err(|_| "People are unavailable")?;
            PeerResult::Inventory(peer_candidates(
                &ticket.context.account_id,
                &metrics,
                &devices,
                &people,
            ))
        }
        PeerAction::Check { target, .. } => match controller
            .peer_completed_run_report(target.clone(), binding.bundle.clone())
            .await
        {
            Ok(report) => {
                let local = controller
                    .local_completed_view(&binding.bundle)
                    .await
                    .map(|local| super::managed_state::CompletedPair {
                        local,
                        captured_at: std::time::Instant::now(),
                    });
                PeerResult::CompletedReport {
                    report: Box::new(report),
                    local,
                }
            }
            Err(centeral::service::PeerManagedRunUnavailable::Unsupported) => {
                PeerResult::Unsupported
            }
            Err(centeral::service::PeerManagedRunUnavailable::Unavailable) => {
                PeerResult::Unavailable
            }
        },
        _ => return Err("Not an observation action".into()),
    };
    verify_peer_binding(controller, binding).await?;
    Ok(result)
}

fn peer_candidates(
    account: &str,
    metrics: &[centeral_sdk::protocol::ConnectionMetricRecord],
    devices: &[centeral_sdk::protocol::DeviceRecord],
    people: &[centeral_sdk::protocol::AccountRecord],
) -> Vec<PeerCandidate> {
    let mut candidates = metrics
        .iter()
        .filter_map(|metric| {
            if metrics
                .iter()
                .filter(|other| {
                    other.account_public_key == metric.account_public_key
                        && other.device_id == metric.device_id
                })
                .count()
                != 1
            {
                return None;
            }
            let (label, needs_identity) = if metric.account_public_key == account {
                let mut rows = devices.iter().filter(|device| {
                    device.id == metric.device_id && !device.revoked && !device.current
                });
                let device = rows.next()?;
                if rows.next().is_some() {
                    return None;
                }
                let name = device.name.trim();
                (
                    if name.is_empty() {
                        "Linked device".into()
                    } else {
                        name.into()
                    },
                    name.is_empty()
                        || devices
                            .iter()
                            .filter(|other| {
                                !other.revoked && !other.current && other.name.trim() == name
                            })
                            .count()
                            != 1,
                )
            } else {
                let mut rows = people.iter().filter(|person| {
                    person.public_key == metric.account_public_key
                        && person.status == centeral_sdk::protocol::ConnectionStatus::Connected
                });
                let person = rows.next()?;
                if rows.next().is_some() {
                    return None;
                }
                let single = metrics
                    .iter()
                    .filter(|other| other.account_public_key == metric.account_public_key)
                    .count()
                    == 1;
                let name = person
                    .display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty());
                (
                    match (name, single) {
                        (Some(name), true) => format!("{name}’s device"),
                        (Some(name), false) => format!("Device belonging to {name}"),
                        _ => "Connected person's device".into(),
                    },
                    !single || name.is_none(),
                )
            };
            Some(PeerCandidate {
                target: centeral::service::PeerManagedRunTarget {
                    account_public_key: metric.account_public_key.clone(),
                    device_id: metric.device_id.clone(),
                    generation: metric.generation,
                },
                label,
                needs_identity,
            })
        })
        .collect::<Vec<_>>();
    // Names are presentation only: duplicates across people/accounts or local
    // devices require deliberate public identity details before selection.
    let mut labels = std::collections::BTreeMap::new();
    for candidate in &candidates {
        *labels.entry(candidate.label.clone()).or_insert(0usize) += 1;
    }
    for candidate in &mut candidates {
        candidate.needs_identity |= labels.get(&candidate.label).copied().unwrap_or(0) != 1;
    }
    candidates
}

fn local_report_requests(
    data: &RegistryData,
    requests: &[ManagedSyncRequestRecord],
    account: &str,
) -> Vec<ManagedSyncRequestRecord> {
    requests
        .iter()
        .filter(|request| {
            data.records
                .iter()
                .filter(|record| {
                    record.view.account_id == account
                        && record.approval == **request
                        && report_request_matches(&record.view, request)
                })
                .count()
                == 1
        })
        .cloned()
        .collect()
}

async fn execute_inner(
    controller: &ManagedSyncController,
    ticket: &Ticket,
    native: &KnownNativeRoots,
) -> Result<String, String> {
    let registry = Registry::open(&ticket.context.config_dir)?;
    let mut data = registry.load()?;
    match &ticket.action {
        Action::Approve(review) => {
            if review.request.intent.expected_account != ticket.context.account_id
                || !review.caller_relinquished
            {
                return Err("Review this account and stop the application's existing folder worker before approving".into());
            }
            let proof =
                RootProof::open_existing(review.root.selected_path()).map_err(|e| e.to_string())?;
            proof
                .verify_snapshot(&review.root)
                .map_err(|e| e.to_string())?;
            registry.check_roots(&proof, &data, native.paths()?, None)?;
            let pending = PendingApproval {
                store_id: StoreId::generate(),
                review: review.clone(),
            };
            data.approvals.push(pending.clone());
            registry.save(&data)?;
            return resolve_approval(controller, &registry, &mut data, pending, native, ticket)
                .await;
        }
        Action::ResolveApproval(expected) => {
            return resolve_approval(
                controller,
                &registry,
                &mut data,
                expected.clone(),
                native,
                ticket,
            )
            .await;
        }
        Action::CancelApproval(expected) => {
            if expected.review.request.intent.expected_account != ticket.context.account_id {
                return Err("Saved approval belongs to a different account".into());
            }
            return cancel_approval(controller, &registry, &mut data, expected).await;
        }
        Action::Decline(expected) => {
            if expected.intent.expected_account != ticket.context.account_id {
                return Err("Request account changed".into());
            }
            let result = controller
                .decline(expected)
                .await
                .map_err(|response| response_error(*response))?;
            if result.status != ManagedSyncStatus::Declined {
                return Err("Request decline is not complete".into());
            }
            return Ok("Request declined; no local folder was attached".into());
        }
        Action::StopApplication(app) => {
            return stop_application(
                controller,
                &registry,
                &mut data,
                app,
                &ticket.context.account_id,
            )
            .await;
        }
        _ => {}
    }
    let expected = match &ticket.action {
        Action::Refresh => return Ok("Managed folders refreshed".into()),
        Action::Peer(_) => return Err("Device reports require their observation owner".into()),
        Action::Sync(row)
        | Action::Pause(row)
        | Action::Resume(row)
        | Action::Stop(row)
        | Action::Recover(row)
        | Action::FinishSetup(row) => row,
        Action::Approve(_)
        | Action::ResolveApproval(_)
        | Action::CancelApproval(_)
        | Action::Decline(_)
        | Action::StopApplication(_)
        | Action::AcknowledgeDrain(_) => unreachable!(),
    };
    if expected.account_id != ticket.context.account_id {
        return Err("Managed folder account changed".into());
    }
    let index = data
        .records
        .iter()
        .position(|r| &r.view == expected)
        .ok_or("Managed folder changed; refresh and review it")?;
    if matches!(&ticket.action, Action::Recover(_)) {
        return recover_record(controller, &registry, &mut data, index, ticket, native).await;
    }
    if data.records[index].completed_cycle.is_some() {
        return Err(
            "Previous cleanup acknowledgment needs explicit recovery before another operation"
                .into(),
        );
    }
    if data.records[index].in_flight.is_some() {
        return Err("Previous managed work needs explicit recovery; it was not retried".into());
    }
    let mut record = data.records[index].clone();
    match &ticket.action {
        Action::Sync(_) | Action::FinishSetup(_) => {
            if !record.view.enabled || record.view.stopped {
                return Err("Managed folder is paused or stopped".into());
            }
            let lease = controller
                .lease(&record.approval)
                .await
                .map_err(|response| response_error(*response))?;
            run_cycle(
                controller,
                CycleRegistry {
                    registry: &registry,
                    data: &mut data,
                    index,
                },
                lease,
                native,
                ticket,
                matches!(&ticket.action, Action::FinishSetup(_)),
            )
            .await
        }
        Action::Pause(_) => {
            let current = current_record(controller, &record).await?;
            let approved = if current.status == ManagedSyncStatus::Paused {
                current
            } else {
                controller
                    .pause(&current)
                    .await
                    .map_err(|response| response_error(*response))?
            };
            if approved.status != ManagedSyncStatus::Paused {
                return Err("Pause did not reach its durable paused state".into());
            }
            record.approval = approved;
            record.view.revision = record.approval.revision;
            record.view.enabled = false;
            record.view.last_result = Some("Paused after owned work finished".into());
            data.records[index] = record;
            registry.save(&data)?;
            Ok("Managed folder paused; files and sharing grants were kept".into())
        }
        Action::Stop(_) => {
            // The service also waits its retained cycles/data calls. This is only
            // dispatched after State's actual local worker completion barrier.
            let current = current_record(controller, &record).await?;
            let stopped = if current.status == ManagedSyncStatus::Stopped {
                current
            } else {
                controller
                    .stop(&current)
                    .await
                    .map_err(|response| response_error(*response))?
            };
            if stopped.status != ManagedSyncStatus::Stopped {
                return Err("Stop did not reach its durable stopped state".into());
            }
            record.approval = stopped;
            record.view.revision = record.approval.revision;
            record.view.enabled = false;
            record.view.stopped = true;
            record.view.last_result =
                Some("Stopped managing; files, resources and grants kept".into());
            data.records[index] = record;
            registry.save(&data)?;
            Ok("Stopped managing this folder; files, resources and grants were kept".into())
        }
        Action::Resume(_) => {
            if record.view.enabled || record.view.stopped {
                return Err("Review a paused attachment before resuming".into());
            }
            let current = current_record(controller, &record).await?;
            let lease = if current.status == ManagedSyncStatus::Approved {
                controller
                    .lease(&current)
                    .await
                    .map_err(|response| response_error(*response))?
            } else {
                controller
                    .resume(&current, sdk_mode(record.view.mode))
                    .await
                    .map_err(|response| response_error(*response))?
            };
            record.approval = lease.record().clone();
            record.view.revision = record.approval.revision;
            record.view.enabled = true;
            record.view.needs_review = true;
            record.view.last_result =
                Some("Resume approved; local binding needs completion".into());
            data.records[index] = record;
            registry.save(&data)?;
            run_cycle(
                controller,
                CycleRegistry {
                    registry: &registry,
                    data: &mut data,
                    index,
                },
                lease,
                native,
                ticket,
                true,
            )
            .await
        }
        Action::Peer(_)
        | Action::Refresh
        | Action::Approve(_)
        | Action::ResolveApproval(_)
        | Action::CancelApproval(_)
        | Action::Decline(_)
        | Action::StopApplication(_)
        | Action::Recover(_)
        | Action::AcknowledgeDrain(_) => unreachable!(),
    }
}

struct CycleRegistry<'a> {
    registry: &'a Registry,
    data: &'a mut RegistryData,
    index: usize,
}

async fn run_cycle(
    controller: &ManagedSyncController,
    saved: CycleRegistry<'_>,
    lease: ManagedSyncLease,
    native: &KnownNativeRoots,
    ticket: &Ticket,
    explicit_rebind: bool,
) -> Result<String, String> {
    let CycleRegistry {
        registry,
        data,
        index,
    } = saved;
    let mut record = data.records[index].clone();
    if lease.record() != &record.approval {
        return Err("Managed lease does not match the saved approval".into());
    }
    let proof = RootProof::open_existing(&record.view.local_root).map_err(|e| e.to_string())?;
    proof
        .verify_snapshot(&record.root)
        .map_err(|e| e.to_string())?;
    registry.check_roots(&proof, data, native.paths()?, Some(&record.store_id))?;
    let cycle = lease
        .begin_cycle()
        .await
        .map_err(|response| response_error(*response))?;
    let instance = cycle.provider_instance().to_owned();
    record.in_flight = Some(cycle.receipt().clone());
    record.view.needs_review = true;
    record.view.last_result = Some("Managed sync was admitted; completion is pending".into());
    data.records[index] = record.clone();
    if let Err(error) = registry.save(data) {
        // No engine/local operation started. The uncertain local write remains
        // visible and is never overwritten merely to make the receipt look clean.
        let cleanup = cycle
            .finish(Ok(()))
            .await
            .map_err(|response| response_error(*response));
        return Err(combine(error, cleanup.err()));
    }
    let transport = Arc::new(CycleTransport::new(cycle));
    let config = store_path(
        &ticket.context.config_dir,
        &record.view.account_id,
        &record.view.application_id,
        &record.store_id,
    );
    let opened = match &record.engine_approval {
        Some(previous) if previous != &record.approval && explicit_rebind => {
            ManagedExistingEngine::rebind_saved(
                config,
                record.view.local_root.clone(),
                previous.clone(),
                record.approval.clone(),
                instance,
                transport.clone(),
            )
            .await
        }
        Some(previous) if previous != &record.approval => Err(centeralsync_core::Error::Centeral(
            "Changed managed approval requires explicit resume review".into(),
        )),
        _ => {
            ManagedExistingEngine::open(
                config,
                record.view.local_root.clone(),
                record.approval.clone(),
                instance,
                transport.clone(),
            )
            .await
        }
    };
    let (outcome, local_cleanup, completion) = match opened {
        Ok(mut engine) => {
            record.engine_approval = Some(engine.approval().clone());
            let expected = engine.attachment().clone();
            let synced = engine.sync_expected_completion(&expected).await;
            let completion = synced
                .as_ref()
                .ok()
                .and_then(|result| result.completed.clone());
            record.view.set = Some(engine.attachment().clone());
            let cleanup = match engine.local_closure_status() {
                Ok(ManagedLocalClosure::Settled) => Ok(()),
                Ok(ManagedLocalClosure::RecoveryPending) => {
                    Err("Local folder recovery remains pending".into())
                }
                Err(error) => Err(error.to_string()),
            };
            drop(engine);
            (
                synced
                    .map(|result| {
                        let report = result.report;
                        format!(
                            "{} uploaded, {} downloaded, {} conflict(s)",
                            report.uploaded, report.downloaded, report.conflicts
                        )
                    })
                    .map_err(|e| e.to_string()),
                cleanup,
                completion,
            )
        }
        Err(error) => (
            Err(error.to_string()),
            Err(
                "Managed engine did not open completely; inspect its saved setup before recovery"
                    .into(),
            ),
            None,
        ),
    };
    // A leaked engine/transport owner is unresolved work, never a clean stop.
    let finished = match Arc::try_unwrap(transport) {
        Ok(transport) => transport.finish(local_cleanup, completion).await,
        Err(_) => Err("Managed transport still has an owner after engine completion".into()),
    };
    let closed = finished.is_ok();
    let review_after = outcome.is_err();
    if closed {
        record.completed_cycle = record.in_flight.take();
    }
    record.view.needs_review = true;
    let result = match (outcome, finished) {
        (Ok(message), Ok(())) => Ok(message),
        (Err(error), Ok(())) => Err(error),
        (Ok(message), Err(cleanup)) => {
            Err(format!("{message}; cleanup remains unresolved: {cleanup}"))
        }
        (Err(error), Err(cleanup)) => Err(combine(error, Some(cleanup))),
    };
    record.view.last_result = Some(match &result {
        Ok(message) | Err(message) => message.clone(),
    });
    data.records[index] = record;
    if let Err(error) = registry.save(data) {
        return Err(combine(
            result.err().unwrap_or_else(|| "Sync finished".into()),
            Some(format!("Saving its result failed: {error}")),
        ));
    }
    if closed {
        acknowledge_completed(controller, registry, data, index, review_after).await?;
        if result.is_ok() {
            // Shared recovery acknowledgment cannot establish a prior sync outcome.
            // Only this normal, fully closed successful cycle records new history.
            let completed_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            if completed_at > 0 {
                data.records[index].view.last_completed_sync_ms = Some(completed_at);
                registry.save(data)?;
            }
        }
    }
    result
}

fn reconcile_status(
    registry: &Registry,
    data: &mut RegistryData,
    requests: &[ManagedSyncRequestRecord],
    account: &str,
) -> Result<(), String> {
    let mut changed = false;
    for record in data
        .records
        .iter_mut()
        .filter(|record| record.view.account_id == account)
    {
        let Some(current) = requests.iter().find(|r| {
            r.app_id == record.approval.app_id && r.operation_id == record.approval.operation_id
        }) else {
            continue;
        };
        if current == &record.approval {
            continue;
        }
        if current.intent != record.approval.intent
            || current.attachment_id != record.approval.attachment_id
            || current.selected_mode != record.approval.selected_mode
            || current.revision < record.approval.revision
        {
            record.view.needs_review = true;
            record.view.last_result =
                Some("Native approval identity changed; keep local data and review it".into());
            changed = true;
            continue;
        }
        if record.in_flight.is_some() {
            record.view.needs_review = true;
            record.view.last_result = Some("Native status changed while a local cleanup receipt remains. Recover it before continuing.".into());
            changed = true;
            continue;
        }
        if matches!(
            current.status,
            ManagedSyncStatus::Pending | ManagedSyncStatus::Declined | ManagedSyncStatus::Cancelled
        ) {
            return Err("Native attachment status does not match its retained local record".into());
        }
        record.approval = current.clone();
        record.view.revision = current.revision;
        record.view.enabled = current.status == ManagedSyncStatus::Approved;
        record.view.stopped = current.status == ManagedSyncStatus::Stopped;
        if matches!(
            current.status,
            ManagedSyncStatus::Pausing
                | ManagedSyncStatus::Stopping
                | ManagedSyncStatus::NeedsReview
        ) || (current.status == ManagedSyncStatus::Approved
            && record.engine_approval.as_ref() != Some(current))
        {
            record.view.needs_review = true;
        }
        record.view.last_result = Some(format!(
            "Native state reconciled: {:?}. Prior synchronization outcomes are unchanged.",
            current.status
        ));
        changed = true;
    }
    if changed {
        registry.save(data)?;
    }
    Ok(())
}

async fn list_requests(
    controller: &ManagedSyncController,
    account: &str,
) -> Result<Vec<ManagedSyncRequestRecord>, String> {
    let mut after = None;
    let mut rows = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    loop {
        let page = controller
            .list_requests(after.as_ref(), 64)
            .await
            .map_err(|response| response_error(*response))?;
        for row in &page {
            if row.intent.expected_account != account
                || !seen.insert((row.app_id.clone(), row.operation_id.clone()))
            {
                return Err("Managed request account or pagination changed; refresh".into());
            }
        }
        if let Some(last) = page.last() {
            after = Some(ManagedSyncCursor {
                app_id: last.app_id.clone(),
                namespace: last.operation_id.namespace.clone(),
                sequence: last.operation_id.sequence,
            });
        }
        let done = page.len() < 64;
        rows.extend(page);
        if done {
            return Ok(rows);
        }
    }
}

fn matching_request<'a>(
    rows: &'a [ManagedSyncRequestRecord],
    pending: &PendingApproval,
) -> Result<&'a ManagedSyncRequestRecord, String> {
    let original = &pending.review.request;
    let current = rows
        .iter()
        .find(|r| r.app_id == original.app_id && r.operation_id == original.operation_id)
        .ok_or("Saved approval request is no longer available")?;
    if current.intent != original.intent {
        return Err("Saved approval intent changed".into());
    }
    Ok(current)
}

async fn resolve_approval(
    controller: &ManagedSyncController,
    registry: &Registry,
    data: &mut RegistryData,
    pending: PendingApproval,
    native: &KnownNativeRoots,
    ticket: &Ticket,
) -> Result<String, String> {
    let position = data
        .approvals
        .iter()
        .position(|p| p == &pending)
        .ok_or("Saved approval changed; refresh")?;
    if pending.review.request.intent.expected_account != ticket.context.account_id {
        return Err("Saved approval belongs to a different account".into());
    }
    let proof =
        RootProof::open_existing(pending.review.root.selected_path()).map_err(|e| e.to_string())?;
    proof
        .verify_snapshot(&pending.review.root)
        .map_err(|e| e.to_string())?;
    registry.check_roots(&proof, data, native.paths()?, Some(&pending.store_id))?;
    let rows = list_requests(controller, &ticket.context.account_id).await?;
    let current = matching_request(&rows, &pending)?;
    let lease = if current == &pending.review.request {
        controller
            .approve(
                current,
                pending.store_id.as_str().into(),
                sdk_mode(pending.review.mode),
            )
            .await
            .map_err(|response| response_error(*response))?
    } else if current.status == ManagedSyncStatus::Approved
        && current.attachment_id.as_deref() == Some(pending.store_id.as_str())
        && current.selected_mode == Some(sdk_mode(pending.review.mode))
    {
        controller
            .lease(current)
            .await
            .map_err(|response| response_error(*response))?
    } else {
        return Err(
            "Saved approval changed or was withdrawn; no new attachment was created".into(),
        );
    };
    let approval = lease.record().clone();
    if approval.intent != pending.review.request.intent
        || approval.app_id != pending.review.request.app_id
        || approval.operation_id != pending.review.request.operation_id
        || approval.status != ManagedSyncStatus::Approved
        || approval.attachment_id.as_deref() != Some(pending.store_id.as_str())
        || approval.selected_mode != Some(sdk_mode(pending.review.mode))
    {
        return Err("Approval response does not match the saved local review".into());
    }
    let record = StoredAttachment {
        view: Attachment {
            id: pending.store_id.as_str().into(),
            revision: approval.revision,
            account_id: approval.intent.expected_account.clone(),
            application_id: approval.app_id.clone(),
            application_name: approval.intent.descriptor.name().to_owned(),
            sync_point_id: approval.intent.descriptor.set_id().into(),
            local_root: pending.review.root.selected_path().into(),
            mode: pending.review.mode,
            enabled: true,
            stopped: false,
            needs_review: true,
            set: None,
            last_result: Some("Approved; first managed sync is pending".into()),
            last_completed_sync_ms: None,
        },
        store_id: pending.store_id,
        root: pending.review.root,
        approval,
        engine_approval: None,
        in_flight: None,
        completed_cycle: None,
    };
    data.approvals.remove(position);
    data.records.push(record);
    registry.save(data)?;
    let index = data.records.len() - 1;
    run_cycle(
        controller,
        CycleRegistry {
            registry,
            data,
            index,
        },
        lease,
        native,
        ticket,
        false,
    )
    .await
}

async fn cancel_approval(
    controller: &ManagedSyncController,
    registry: &Registry,
    data: &mut RegistryData,
    pending: &PendingApproval,
) -> Result<String, String> {
    let position = data
        .approvals
        .iter()
        .position(|p| p == pending)
        .ok_or("Saved approval changed; refresh")?;
    let rows = list_requests(controller, &pending.review.request.intent.expected_account).await?;
    let current = matching_request(&rows, pending)?;
    if current == &pending.review.request {
        controller
            .decline(current)
            .await
            .map_err(|response| response_error(*response))?;
    } else if current.attachment_id.as_deref() == Some(pending.store_id.as_str())
        && current.selected_mode == Some(sdk_mode(pending.review.mode))
    {
        if current.status != ManagedSyncStatus::Stopped {
            let stopped = controller
                .stop(current)
                .await
                .map_err(|response| response_error(*response))?;
            if stopped.status != ManagedSyncStatus::Stopped
                || stopped.app_id != current.app_id
                || stopped.operation_id != current.operation_id
                || stopped.intent != current.intent
                || stopped.attachment_id != current.attachment_id
            {
                return Err("Approval stop has not proved final closure".into());
            }
        }
    } else if !matches!(
        current.status,
        ManagedSyncStatus::Declined | ManagedSyncStatus::Cancelled
    ) {
        return Err("Saved approval changed; review its current state before cancellation".into());
    }
    data.approvals.remove(position);
    registry.save(data)?;
    Ok("Saved approval canceled; local files, resources and grants were kept".into())
}

struct RecoveryAdapter(ManagedSyncRecovery);
impl ManagedRecoveryAuthority for RecoveryAdapter {
    fn validate(&self) -> centeral_sdk::Result<ManagedRecoveryBinding> {
        let binding = self
            .0
            .validate()
            .map_err(|r| centeral_sdk::Error::Protocol(response_error(*r)))?;
        Ok(ManagedRecoveryBinding {
            approval: binding.approval,
            provider_instance: binding.provider_instance,
        })
    }
}

async fn current_record(
    controller: &ManagedSyncController,
    record: &StoredAttachment,
) -> Result<ManagedSyncRequestRecord, String> {
    let rows = list_requests(controller, &record.view.account_id).await?;
    let current = rows
        .into_iter()
        .find(|r| {
            r.app_id == record.approval.app_id && r.operation_id == record.approval.operation_id
        })
        .ok_or("Managed request is no longer available")?;
    if current.intent != record.approval.intent
        || current.attachment_id != record.approval.attachment_id
        || current.selected_mode != record.approval.selected_mode
        || current.revision < record.approval.revision
    {
        return Err("Managed attachment authority changed; keep local data and review it".into());
    }
    Ok(current)
}

async fn recover_record(
    controller: &ManagedSyncController,
    registry: &Registry,
    data: &mut RegistryData,
    index: usize,
    ticket: &Ticket,
    native: &KnownNativeRoots,
) -> Result<String, String> {
    let mut record = data.records[index].clone();
    if record.completed_cycle.is_some() {
        acknowledge_completed(controller, registry, data, index, true).await?;
        return Ok(
            "Previous cleanup acknowledgment was reconciled; review before syncing again".into(),
        );
    }
    let receipt = record
        .in_flight
        .clone()
        .ok_or("No retained cycle receipt; use Finish setup or Sync now for an explicit retry")?;
    let proof = RootProof::open_existing(&record.view.local_root).map_err(|e| e.to_string())?;
    proof
        .verify_snapshot(&record.root)
        .map_err(|e| e.to_string())?;
    registry.check_roots(&proof, data, native.paths()?, Some(&record.store_id))?;
    if let Some(completed) = controller
        .completed_cycle(&receipt)
        .await
        .map_err(|response| response_error(*response))?
    {
        if completed.receipt != receipt {
            return Err("Completed cleanup receipt changed".into());
        }
        record.in_flight = None;
        record.completed_cycle = Some(receipt.clone());
        record.view.needs_review = true;
        record.view.last_result =
            Some("Prior cleanup completed; its synchronization outcome remains unqualified".into());
        data.records[index] = record;
        registry.save(data)?;
        acknowledge_completed(controller, registry, data, index, true).await?;
        return Ok("Exact prior cleanup completion was reconciled; review before retry".into());
    }
    let current = current_record(controller, &record).await?;
    if controller
        .recovery_receipt(&current)
        .await
        .map_err(|response| response_error(*response))?
        .as_ref()
        != Some(&receipt)
    {
        return Err(
            "The Provider and local recovery receipts differ; no receipt was cleared".into(),
        );
    }
    let token = controller
        .recover_cycle(&current, &receipt)
        .await
        .map_err(|response| response_error(*response))?;
    let adapter = RecoveryAdapter(token);
    let witness = adapter.validate().map_err(|e| e.to_string())?;
    let previous = record
        .engine_approval
        .clone()
        .unwrap_or_else(|| record.approval.clone());
    let config = store_path(
        &ticket.context.config_dir,
        &record.view.account_id,
        &record.view.application_id,
        &record.store_id,
    );
    let local = if previous != record.approval {
        ManagedExistingEngine::recover_rebind_local(
            config,
            record.view.local_root.clone(),
            previous,
            record.approval.clone(),
            &witness.provider_instance,
            &adapter,
        )
        .map(|result| {
            record.engine_approval = Some(result.saved_approval);
            result.closure
        })
    } else {
        ManagedExistingEngine::recover_saved_local(
            config,
            record.view.local_root.clone(),
            previous,
            &witness.provider_instance,
            &adapter,
        )
    };
    let settled = match local {
        Ok(ManagedLocalClosure::Settled) => Ok(()),
        Ok(ManagedLocalClosure::RecoveryPending) => {
            Err("Local recovery still has pending work".into())
        }
        Err(error) => Err(error.to_string()),
    };
    adapter
        .0
        .finish(settled)
        .await
        .map_err(|response| response_error(*response))?;
    record.completed_cycle = record.in_flight.take();
    record.approval = current;
    record.view.revision = record.approval.revision;
    record.view.enabled = record.approval.status == ManagedSyncStatus::Approved;
    record.view.needs_review = true;
    record.view.last_result = Some("Local recovery finished; no synchronization or remote grants were performed. Review the next action.".into());
    data.records[index] = record;
    registry.save(data)?;
    acknowledge_completed(controller, registry, data, index, true).await?;
    Ok("Local recovery finished; files and remote grants were kept".into())
}

async fn stop_application(
    controller: &ManagedSyncController,
    registry: &Registry,
    data: &mut RegistryData,
    app: &str,
    account: &str,
) -> Result<String, String> {
    // Caller closes this app's admission and waits State::is_quiescent first.
    // No registration removal occurs here. Root may unregister only after the
    // refreshed State::can_remove_application predicate passes.
    let pending = data
        .approvals
        .iter()
        .filter(|p| {
            p.review.request.app_id == app && p.review.request.intent.expected_account == account
        })
        .cloned()
        .collect::<Vec<_>>();
    for approval in pending {
        cancel_approval(controller, registry, data, &approval).await?;
    }
    for index in 0..data.records.len() {
        let mut record = data.records[index].clone();
        if record.view.application_id != app
            || record.view.account_id != account
            || record.view.stopped
        {
            continue;
        }
        if record.completed_cycle.is_some() {
            acknowledge_completed(controller, registry, data, index, true).await?;
            record = data.records[index].clone();
        }
        if record.in_flight.is_some() {
            return Err(
                "Recover unfinished local folder work before removing integration data".into(),
            );
        }
        let current = current_record(controller, &record).await?;
        let stopped = controller
            .stop(&current)
            .await
            .map_err(|response| response_error(*response))?;
        if stopped.status != ManagedSyncStatus::Stopped
            || stopped.intent != current.intent
            || stopped.app_id != current.app_id
            || stopped.operation_id != current.operation_id
            || stopped.attachment_id != current.attachment_id
        {
            return Err("Managed stop has not proved final closure".into());
        }
        record.approval = stopped;
        record.view.revision = record.approval.revision;
        record.view.enabled = false;
        record.view.stopped = true;
        record.view.last_result = Some("Stopped before integration data removal".into());
        data.records[index] = record;
        registry.save(data)?;
    }
    // Reconcile native request owners even if an earlier approval response was
    // lost before local publication. Backend Stop still waits its real owners.
    for request in list_requests(controller, account)
        .await?
        .into_iter()
        .filter(|r| r.app_id == app)
    {
        if request.status == ManagedSyncStatus::Pending {
            controller
                .decline(&request)
                .await
                .map_err(|response| response_error(*response))?;
        } else if !request.status.is_terminal() {
            let stopped = controller
                .stop(&request)
                .await
                .map_err(|response| response_error(*response))?;
            if stopped.status != ManagedSyncStatus::Stopped {
                return Err("Managed request is still stopping".into());
            }
        }
    }
    Ok("Managed folders stopped; integration data can now be reviewed for removal".into())
}

async fn acknowledge_completed(
    controller: &ManagedSyncController,
    registry: &Registry,
    data: &mut RegistryData,
    index: usize,
    needs_review_after: bool,
) -> Result<(), String> {
    let receipt = data.records[index]
        .completed_cycle
        .clone()
        .ok_or("No durable local completion witness exists")?;
    let proof = controller
        .completed_cycle(&receipt)
        .await
        .map_err(|response| response_error(*response))?
        .ok_or("Exact native completion proof is unavailable; local witness retained")?;
    if proof.receipt != receipt {
        return Err("Native completion proof changed".into());
    }
    if !proof.acknowledged {
        controller
            .acknowledge_cycle_completion(&receipt)
            .await
            .map_err(|response| response_error(*response))?;
    }
    let confirmed = controller
        .completed_cycle(&receipt)
        .await
        .map_err(|response| response_error(*response))?
        .ok_or("Acknowledgment proof is unavailable; local witness retained")?;
    if confirmed.receipt != receipt || !confirmed.acknowledged {
        return Err("Native completion acknowledgment is unfinished".into());
    }
    data.records[index].completed_cycle = None;
    data.records[index].view.needs_review = needs_review_after;
    registry.save(data)
}

fn combine(error: String, cleanup: Option<String>) -> String {
    cleanup.map_or_else(|| error.clone(), |other| format!("{error}; {other}"))
}
fn response_error(response: Response) -> String {
    match response {
        Response::Error { code, message } => format!("{code}: {message}"),
        _ => "Unexpected internal managed-sync response variant".into(),
    }
}
fn sdk_mode(mode: SyncMode) -> ManagedSyncMode {
    match mode {
        SyncMode::SendReceive => ManagedSyncMode::SendReceive,
        SyncMode::SendOnly => ManagedSyncMode::SendOnly,
        SyncMode::ReceiveOnly => ManagedSyncMode::ReceiveOnly,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn equal_device_labels_require_explicit_public_identity_selection() {
        use centeral_sdk::protocol::{
            AccountRecord, ConnectionMetricRecord, ConnectionRoute, ConnectionStatus, DeviceRecord,
        };
        let own = "a".repeat(64);
        let first = "b".repeat(64);
        let second = "c".repeat(64);
        let metric = |account: String, device: &str| ConnectionMetricRecord {
            account_public_key: account,
            device_id: device.repeat(64),
            generation: 7,
            route: ConnectionRoute::Direct,
            remote_endpoint: None,
            selected_local_candidate: None,
            transport_socket: None,
            sent_frame_bytes: 0,
            received_frame_bytes: 0,
            sent_frames: 0,
            received_frames: 0,
            connected_elapsed_ms: 1,
        };
        let people = [first.clone(), second.clone()]
            .into_iter()
            .map(|public_key| AccountRecord {
                public_key,
                display_name: Some("Alex".into()),
                status: ConnectionStatus::Connected,
                connected_at: None,
            })
            .collect::<Vec<_>>();
        let devices = vec![DeviceRecord {
            id: "f".repeat(64),
            name: "Alex’s device".into(),
            platform: "Linux".into(),
            added_at: 0,
            last_seen_at: 0,
            current: false,
            revoked: false,
        }];
        let candidates = super::peer_candidates(
            &own,
            &[
                metric(first, "d"),
                metric(second, "e"),
                metric(own.clone(), "f"),
            ],
            &devices,
            &people,
        );
        assert_eq!(candidates.len(), 3);
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.label == "Alex’s device" && candidate.needs_identity)
        );
        assert_ne!(candidates[0].target, candidates[1].target);
    }

    use super::*;

    #[test]
    fn local_report_selection_requires_the_full_saved_approval() {
        let directory = tempfile::tempdir().unwrap();
        let mut record = super::super::managed_registry::fixture_record(directory.path());
        record.view.set = Some(centeralsync_core::SyncSet {
            id: record.view.sync_point_id.clone(),
            name: "Owned report fixture".into(),
            local_root: record.view.local_root.clone(),
            account_id: Some(record.view.account_id.clone()),
            group_ids: vec![],
            enabled: true,
            mode: record.view.mode,
            resource_creation_pending: false,
            last_sync_ms: None,
            preserved_copies: vec![],
        });
        let original = record.approval.clone();
        let account = record.view.account_id.clone();
        let mut data = RegistryData::default();
        data.records.push(record);
        assert_eq!(
            local_report_requests(&data, std::slice::from_ref(&original), &account),
            vec![original.clone()]
        );
        let mut other_operation = original.clone();
        other_operation.operation_id.sequence += 1;
        assert!(
            report_request_matches(&data.records[0].view, &other_operation),
            "visible fields alone cannot identify the saved operation"
        );
        assert!(local_report_requests(&data, &[other_operation], &account).is_empty());
        assert!(
            local_report_requests(&data, std::slice::from_ref(&original), &"a".repeat(64))
                .is_empty()
        );
        data.records.push(data.records[0].clone());
        assert!(
            local_report_requests(&data, &[original], &account).is_empty(),
            "duplicate saved owners cannot select a report"
        );
    }

    #[test]
    fn native_paused_status_repairs_local_publication_without_touching_another_account() {
        let temp = tempfile::tempdir().unwrap();
        let private = temp.path().join("centeral");
        let root_a = temp.path().join("a");
        let root_b = temp.path().join("b");
        std::fs::create_dir(&private).unwrap();
        std::fs::create_dir(&root_a).unwrap();
        std::fs::create_dir(&root_b).unwrap();
        let row_a = super::super::managed_registry::fixture_record(&root_a);
        let mut row_b = super::super::managed_registry::fixture_record(&root_b);
        row_b.view.account_id = "a".repeat(64);
        row_b.approval.intent.expected_account = row_b.view.account_id.clone();
        row_b.store_id = StoreId::try_from("d".repeat(32)).unwrap();
        row_b.view.id = row_b.store_id.as_str().into();
        row_b.approval.attachment_id = Some(row_b.view.id.clone());
        assert_eq!(row_a.approval.app_id, row_b.approval.app_id);
        assert_eq!(row_a.approval.operation_id, row_b.approval.operation_id);
        let saved_other = serde_json::to_vec(&row_b).unwrap();
        let mut data = RegistryData::default();
        data.records = vec![row_a.clone(), row_b];
        let registry = Registry::open(&private).unwrap();
        registry.save(&data).unwrap();
        let mut paused = row_a.approval.clone();
        paused.status = ManagedSyncStatus::Paused;
        paused.revision += 1;
        reconcile_status(
            &registry,
            &mut data,
            &[paused.clone()],
            &row_a.view.account_id,
        )
        .unwrap();
        let loaded = registry.load().unwrap();
        assert_eq!(loaded.records[0].approval, paused);
        assert!(!loaded.records[0].view.enabled);
        assert_eq!(loaded.records[0].view.revision, 2);
        assert_eq!(serde_json::to_vec(&loaded.records[1]).unwrap(), saved_other);
    }
}
