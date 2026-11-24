//! Exercise the actual desktop owner beside the existing retained Provider pair.
//! Only explicit temporary chooser results are supplied; transport, catalog,
//! request framing, storage, commit and cleanup remain the production paths.
use crate::transfer_goodput::Context;
#[path = "shared_folders_inspection_fixture.rs"]
mod inspection_fixture;
#[path = "../managed_folder_picker_portal.rs"]
mod managed_folder_picker;
#[path = "shared_folders_model.rs"]
mod shared_folders;
#[path = "shared_folders_copy.rs"]
mod shared_folders_copy;
#[path = "shared_folders_requester.rs"]
mod shared_folders_requester;
#[path = "shared_folders_upload.rs"]
mod shared_folders_upload;
#[path = "shared_folders_transfer_observation.rs"]
mod transfer_observation;

use crate::service::loopback_goodput::OwnedGoodputPair;
use centeral_sdk::{
    Client,
    live_folder::PROTOCOL,
    live_folder_policy::{
        FolderGrant, FolderPolicy, FolderPolicyPreviewRequest, FolderPolicyTarget, FolderPrincipal,
        FolderRights,
    },
    live_folder_upload as upload,
    protocol::{
        Event, GroupRole, ResourceKind, SessionOperationId, SessionStatus, SessionTransport, Target,
    },
};
use futures::FutureExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use shared_folders as ui;
use shared_folders_requester::Controller;
use std::{
    collections::BTreeMap,
    io::Write,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
type Result<T> = std::result::Result<T, String>;
const APP: &str = "centeral.shared-folders";

fn check(value: bool, message: &str) -> Result<()> {
    if value { Ok(()) } else { Err(message.into()) }
}
#[track_caller]
fn dispatch(owner: &Arc<Controller>, operation: ui::Operation) -> Result<()> {
    let current = owner.snapshot();
    let caller_line = std::panic::Location::caller().line();
    let (label, share) = match &operation {
        ui::Operation::ChooseFolder => ("ChooseFolder", None),
        ui::Operation::InspectRecovery(share) => ("InspectRecovery", Some(share)),
        ui::Operation::RetireEmptyRecovery { share, .. } => ("RetireEmptyRecovery", Some(share)),
        ui::Operation::Refresh => ("Refresh", None),
        ui::Operation::Browse(share) => ("Browse", Some(share)),
        ui::Operation::CheckAdditions(share) => ("CheckAdditions", Some(share)),
        ui::Operation::ChooseUpload { share, .. } => ("ChooseUpload", Some(share)),
        ui::Operation::AddFile { share, .. } => ("AddFile", Some(share)),
        ui::Operation::GetUpload { share, .. } => ("GetUpload", Some(share)),
        ui::Operation::CancelUpload { share, .. } => ("CancelUpload", Some(share)),
        ui::Operation::CloseUpload { share, .. } => ("CloseUpload", Some(share)),
        ui::Operation::Stop(share) => ("Stop", Some(share)),
        ui::Operation::ManageAccess(share) => ("ManageAccess", Some(share)),
        ui::Operation::PreviewAccess { share, .. } => ("PreviewAccess", Some(share)),
        ui::Operation::ApplyAccess { share, .. } => ("ApplyAccess", Some(share)),
        ui::Operation::CancelAccess { share, .. } => ("CancelAccess", Some(share)),
        ui::Operation::ReloadAccess { share, .. } => ("ReloadAccess", Some(share)),
        ui::Operation::PrepareAdditions { share, .. } => ("PrepareAdditions", Some(share)),
        ui::Operation::StartAdditions { share, .. } => ("StartAdditions", Some(share)),
        ui::Operation::Start { share, .. } => ("Start", Some(share)),
        ui::Operation::CancelReview { share, .. } => ("CancelReview", Some(share)),
        ui::Operation::LeaveBrowser { share, .. } => ("LeaveBrowser", Some(share)),
        ui::Operation::List { share, .. } => ("List", Some(share)),
        ui::Operation::SaveCopy { share, .. } => ("SaveCopy", Some(share)),
        ui::Operation::CancelCopy { share, .. } => ("CancelCopy", Some(share)),
    };
    let share = share.cloned();
    owner
        .dispatch(ui::Intent {
            scope: current.scope.clone(),
            projection_revision: current.revision,
            operation,
        })
        .map_err(|issue| {
            // fail() may already have published another revision. This is not
            // the projection evaluated inside the admission guard.
            let after_return = owner.snapshot();
            format!(
                "actual Controller admission: {issue:?}; {}",
                json!({
                    "operation": label, "caller_line": caller_line,
                    "pre_dispatch": admission_observation(&current, share.as_ref()),
                    "after_return": admission_observation(&after_return, share.as_ref()),
                    "scope_equal_after_return": current.scope == after_return.scope,
                })
            )
        })
}
fn admission_observation(p: &ui::Projection, share: Option<&ui::ShareKey>) -> Value {
    let screen = match &p.screen {
        ui::Screen::Overview => "overview",
        ui::Screen::Review(_) => "review",
        ui::Screen::Browse(_) => "browse",
        ui::Screen::AddFile(_) => "add-file",
    };
    json!({
        "revision": p.revision, "screen": screen,
        "choose_available": p.choose_available, "refresh_available": p.refresh_available,
        "matching_own_rows": share.map(|key| p.own.iter().filter(|row| row.key == *key).count()),
        "manage_available": share.map(|key| p.own.iter().any(|row| row.key == *key && row.manage_access_available)),
    })
}
async fn observed(
    owner: &Controller,
    predicate: impl Fn(&ui::Projection) -> bool,
) -> ui::Projection {
    let mut current = owner.snapshot();
    loop {
        if predicate(&current) {
            return current;
        }
        current = owner.observe(current.revision).await;
    }
}
fn issue_label(issue: ui::Issue) -> &'static str {
    match issue {
        ui::Issue::Unavailable => "unavailable",
        ui::Issue::PermissionLost => "permission-lost",
        ui::Issue::Changed => "changed",
        ui::Issue::RegistrationChanged => "registration-changed",
        ui::Issue::Unsupported => "unsupported",
        ui::Issue::Io => "io",
        ui::Issue::Cancelled => "cancelled",
    }
}
// Startup is before the intentional picker failures. A terminal attach failure
// must remain visible instead of waiting for a success predicate until timeout.
async fn attached(
    owner: &Controller,
    role: &'static str,
    ready: impl Fn(&ui::Projection) -> bool,
) -> Result<()> {
    let mut current = owner.snapshot();
    loop {
        if let ui::CatalogState::Failed(issue) = current.catalog {
            return Err(format!("{role} attach failed: {}", issue_label(issue)));
        }
        if ready(&current) {
            return Ok(());
        }
        current = owner.observe(current.revision).await;
    }
}
async fn registration_owner_closed(owner: &Controller) -> Result<()> {
    loop {
        let closure = owner.join().await;
        check(
            closure.errors.is_empty() && closure.retained_recovery.is_none(),
            "registration recovery requires clean original joins without retained debt",
        )?;
        if closure.fully_closed() {
            return Ok(());
        }
        check(
            !closure.tasks_joined,
            "registration owner closed with unresolved original work",
        )?;
    }
}
fn add_file_observation(row: &ui::AddFile) -> (&'static str, Option<u64>, Option<u64>) {
    let total = row.source.as_ref().map(|source| source.size);
    match row.phase {
        ui::AddFilePhase::Checking => ("checking", None, total),
        ui::AddFilePhase::Choosing => ("choosing", None, total),
        ui::AddFilePhase::Capturing => ("capturing", None, total),
        ui::AddFilePhase::Ready => ("ready", None, total),
        ui::AddFilePhase::Sending { bytes, total } => ("sending", Some(bytes), Some(total)),
        ui::AddFilePhase::Verifying => ("verifying", None, total),
        ui::AddFilePhase::Added { bytes } => ("added", Some(bytes), total),
        ui::AddFilePhase::Cancelling => ("cancelling", None, total),
        ui::AddFilePhase::Cancelled => ("cancelled", None, total),
        ui::AddFilePhase::Conflict => ("conflict", None, total),
        ui::AddFilePhase::Failed(_) => ("failed", None, total),
        ui::AddFilePhase::RecoveryRequired => ("recovery-required", None, total),
    }
}
// These bounded observations survive cancellation of the exercise future. They
// time the actual Controller workflow, not individual fsync/IPC/network work.
struct AdditionTiming {
    origin: Instant,
    attempt: &'static str,
    payload_bytes: u64,
    marks: BTreeMap<&'static str, u128>,
    samples: Vec<Value>,
    latest: Option<Value>,
    last_phase: Option<&'static str>,
    last_sample_bytes: u64,
    samples_truncated: bool,
    committed_verified: bool,
}
impl AdditionTiming {
    fn new(origin: Instant, attempt: &'static str, payload_bytes: u64) -> Self {
        Self {
            origin,
            attempt,
            payload_bytes,
            marks: BTreeMap::from([("attempt_start", origin.elapsed().as_micros())]),
            samples: Vec::new(),
            latest: None,
            last_phase: None,
            last_sample_bytes: 0,
            samples_truncated: false,
            committed_verified: false,
        }
    }
    fn mark(&mut self, stage: &'static str) {
        self.marks.insert(stage, self.origin.elapsed().as_micros());
    }
    fn sample(&mut self, row: &ui::AddFile) {
        let (phase, bytes, total) = add_file_observation(row);
        let sample = json!({"elapsed_us":self.origin.elapsed().as_micros(),"phase":phase,
            "acknowledged_bytes":bytes,"total_bytes":total});
        if self.last_phase != Some(phase)
            || bytes
                .is_some_and(|bytes| bytes >= self.last_sample_bytes.saturating_add(1024 * 1024))
        {
            if self.samples.len() < 80 {
                self.samples.push(sample.clone());
            } else {
                self.samples_truncated = true;
            }
            self.last_phase = Some(phase);
            if let Some(bytes) = bytes {
                self.last_sample_bytes = bytes;
            }
        }
        self.latest = Some(sample);
    }
    fn report(&self) -> Value {
        let interval = |start: &str, end: &str| {
            self.marks
                .get(end)
                .zip(self.marks.get(start))
                .and_then(|(end, start)| end.checked_sub(*start))
        };
        let transfer_us = interval("add_dispatch", "terminal_and_forget_observed");
        let goodput = if self.committed_verified {
            transfer_us.filter(|elapsed| *elapsed > 0).map(|elapsed| {
                self.payload_bytes as f64 / (1024.0 * 1024.0) / (elapsed as f64 / 1_000_000.0)
            })
        } else {
            None
        };
        json!({"attempt":self.attempt,"payload_bytes":self.payload_bytes,"marks_us":{
                "attempt_start":self.marks.get("attempt_start"),"refresh_dispatch":self.marks.get("refresh_dispatch"),
                "check_dispatch":self.marks.get("check_dispatch"),"caps_list_ready":self.marks.get("caps_list_ready"),
                "choose_dispatch":self.marks.get("choose_dispatch"),"capture_joined_and_confirmable":self.marks.get("capture_joined_and_confirmable"),
                "add_dispatch":self.marks.get("add_dispatch"),"terminal_and_forget_observed":self.marks.get("terminal_and_forget_observed"),
                "close_dispatch":self.marks.get("close_dispatch"),"original_session_retired":self.marks.get("original_session_retired")},
            "samples":self.samples,"latest_observation":self.latest,"samples_truncated":self.samples_truncated,
            "committed_receipt_verified":self.committed_verified,"add_through_terminal_and_forget_us":transfer_us,
            "check_through_original_session_retired_us":interval("check_dispatch", "original_session_retired"),
            "durable_application_workflow_mib_per_second":goodput,
            "observation_semantics":"Controller coalesced ACK observations; not per-chunk latency or physical throughput"})
    }
}

fn projection_summary(owner: &Controller) -> Value {
    let p = owner.snapshot();
    let (catalog, issue) = match p.catalog {
        ui::CatalogState::Loading => ("loading", None),
        ui::CatalogState::Ready => ("ready", None),
        ui::CatalogState::Failed(issue) => ("failed", Some(issue_label(issue))),
    };
    let (screen, copy, cleanup_pending, back_available) = match &p.screen {
        ui::Screen::Overview => ("overview", None, false, false),
        ui::Screen::Review(_) => ("review", None, false, false),
        ui::Screen::AddFile(r) => ("add-file", None, r.cleanup_pending, r.close_available),
        ui::Screen::Browse(r) => (
            "browse",
            r.copy.as_ref().map(|c| match c.phase {
                ui::CopyPhase::ChoosingDestination => "choosing-destination",
                ui::CopyPhase::Receiving { .. } => "receiving",
                ui::CopyPhase::Verifying => "verifying",
                ui::CopyPhase::Committed { .. } => "committed",
                ui::CopyPhase::Cancelling => "cancelling",
                ui::CopyPhase::Failed(_) => "failed",
            }),
            r.copy.as_ref().is_some_and(|c| c.cleanup_pending),
            r.back_available,
        ),
    };
    let addition = match &p.screen {
        ui::Screen::AddFile(row) => {
            let (phase, bytes, total) = add_file_observation(row);
            Some(json!({"phase":phase,"acknowledged_bytes":bytes,"total_bytes":total}))
        }
        _ => None,
    };
    json!({"revision":p.revision,"screen":screen,"catalog":catalog,"catalog_issue":issue,"addition":addition,
        "choose_available":p.choose_available,"refresh_available":p.refresh_available,
        "copy_phase":copy,"copy_cleanup_pending":cleanup_pending,"back_available":back_available})
}

// Public projection observations correlate fixture Controller indices to export
// epochs. They do not expose the service Owner or confer any cleanup authority.
fn diagnostic_controller_scopes(owners: &[Arc<Controller>]) -> Value {
    const MAX_CONTROLLERS: usize = 8;
    const MAX_EXPORTS: usize = 8;
    json!({"controllers_truncated":owners.len() > MAX_CONTROLLERS,
        "controllers":owners.iter().take(MAX_CONTROLLERS).enumerate().map(|(index, owner)| {
            let p = owner.snapshot();
            let review = match &p.screen {
                ui::Screen::Review(review) => Some(json!({"export_id":review.key.export_id,"revision":review.key.revision})),
                _ => None,
            };
            json!({"owner_index":index,"projection_revision":p.revision,"review":review,
                "own_exports_truncated":p.own.len() > MAX_EXPORTS,
                "own_exports":p.own.iter().take(MAX_EXPORTS).map(|share|
                    json!({"export_id":share.key.export_id,"revision":share.key.revision})).collect::<Vec<_>>()})
        }).collect::<Vec<_>>()})
}

async fn unpublished(visitor: &Client, key: &ui::ShareKey) -> Result<()> {
    // A direct checkpoint assertion, not a wait that could erase an unexpected publication.
    let rows = visitor.folder_exports().await.map_err(|e| e.to_string())?;
    for row in &rows {
        row.validate().map_err(|e| e.to_string())?;
    }
    check(
        !rows.iter().any(|row| {
            row.resource.key == key.resource
                && row.resource.public_key == key.public_key
                && row.descriptor.host_account == key.account_id
                && row.descriptor.host_device == key.device_id
                && row.descriptor.state == centeral_sdk::live_folder_catalog::ExportState::Active
        }),
        "folder was published before explicit Start",
    )
}
fn account_policy(owner: &str, visitor: Option<&str>) -> FolderPolicy {
    let read = FolderRights {
        read: true,
        write: false,
    };
    let mut grants = vec![FolderGrant {
        principal: FolderPrincipal::Account {
            account: owner.into(),
        },
        rights: read,
    }];
    if let Some(visitor) = visitor {
        grants.push(FolderGrant {
            principal: FolderPrincipal::Account {
                account: visitor.into(),
            },
            rights: read,
        });
    }
    grants.sort_by(|a, b| a.principal.cmp(&b.principal));
    FolderPolicy {
        version: 1,
        ceiling: read,
        grants,
    }
}
async fn start_selected(
    owner: &Arc<Controller>,
    visitor: &Client,
    visitor_account: &str,
) -> Result<ui::ShareKey> {
    dispatch(owner, ui::Operation::ChooseFolder)?;
    let ready = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Review(r)
        if (r.phase == ui::ExportPhase::Ready && r.access.is_some())
            || matches!(r.phase, ui::ExportPhase::Failed(_)))
    })
    .await;
    let ui::Screen::Review(review) = ready.screen else {
        return Err("actual review absent".into());
    };
    check(
        review.phase == ui::ExportPhase::Ready && review.cancel_available,
        "selected root did not reach actual access review",
    )?;
    let ui::AccessSummary::Current(access) = &review.recipients else {
        return Err("actual current policy audience absent".into());
    };
    check(
        access.prospective
            && access
                .groups
                .iter()
                .any(|group| group.name == "Owned read-only visitors"),
        "actual reviewed audience group missing",
    )?;
    let key = review.key.clone();
    unpublished(visitor, &key).await?;
    let policy = account_policy(&key.account_id, Some(visitor_account));
    policy.validate().map_err(|e| e.to_string())?;
    dispatch(
        owner,
        ui::Operation::PreviewAccess {
            review: review.id,
            share: key.clone(),
            policy: policy.clone(),
        },
    )?;
    let previewed = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Review(r)
        if r.id != review.id || matches!(r.phase, ui::ExportPhase::Failed(_)))
    })
    .await;
    let ui::Screen::Review(previewed) = previewed.screen else {
        return Err("actual initial policy preview absent".into());
    };
    check(
        previewed.phase == ui::ExportPhase::Ready
            && previewed.start_available
            && previewed.key == key
            && matches!(previewed.purpose, ui::ReviewPurpose::StartSharing)
            && previewed
                .access
                .as_ref()
                .is_some_and(|choices| choices.policy == policy),
        "initial Preview did not preserve the exact narrowed owner/visitor policy",
    )?;
    let ui::AccessSummary::Current(access) = &previewed.recipients else {
        return Err("actual prospective effective audience absent".into());
    };
    check(
        access.prospective
            && access.accounts.iter().any(|row| {
                row.rights.account == visitor_account
                    && row.rights.effective.read
                    && !row.rights.effective.write
            }),
        "actual preview omitted the exact read-only visitor",
    )?;
    unpublished(visitor, &key).await?;
    dispatch(
        owner,
        ui::Operation::Start {
            review: previewed.id,
            share: key.clone(),
        },
    )?;
    let started = observed(owner, |p| p.own.iter().any(|r| r.key == key
        && r.phase == ui::ExportPhase::Sharing && r.stop_available)
        || matches!(&p.screen, ui::Screen::Review(r) if matches!(r.phase, ui::ExportPhase::Failed(_)))).await;
    check(
        started.own.iter().any(|row| {
            row.key == key && row.phase == ui::ExportPhase::Sharing && row.stop_available
        }),
        "explicit initial Start did not produce the original active export",
    )?;
    Ok(key)
}

fn upload_journal(config: &Path) -> Result<Value> {
    let bytes = std::fs::read(config.join("shared-folders-requester/operations.json"))
        .map_err(|e| e.to_string())?;
    let state: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    state
        .get("host_upload")
        .filter(|value| value.is_object())
        .cloned()
        .ok_or_else(|| "actual durable additions journal absent".into())
}
async fn prepare_additions_selected(
    owner: &Arc<Controller>,
    visitor: &Client,
    visitor_account: &str,
    source: &Path,
    config: &Path,
    visitor_can_add: bool,
) -> Result<(ui::Review, PathBuf)> {
    dispatch(owner, ui::Operation::ChooseFolder)?;
    let selected = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Review(r)
        if r.phase == ui::ExportPhase::Ready || matches!(r.phase, ui::ExportPhase::Failed(_)))
    })
    .await;
    let ui::Screen::Review(selected) = selected.screen else {
        return Err("additions review absent".into());
    };
    check(
        selected.phase == ui::ExportPhase::Ready
            && matches!(
                selected.additions,
                Some(ui::AdditionsPreparation::Available {
                    prepare_available: true,
                    ..
                })
            ),
        "selected root cannot prepare explicit additions",
    )?;
    unpublished(visitor, &selected.key).await?;
    let mut policy = account_policy(&selected.key.account_id, Some(visitor_account));
    policy.ceiling = FolderRights {
        read: true,
        write: true,
    };
    for grant in &mut policy.grants {
        grant.rights = policy.ceiling;
    }
    policy.validate().map_err(|e| e.to_string())?;
    dispatch(
        owner,
        ui::Operation::PrepareAdditions {
            review: selected.id,
            share: selected.key.clone(),
            policy: policy.clone(),
        },
    )?;
    let prepared = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Review(r)
        if matches!(r.additions, Some(ui::AdditionsPreparation::Prepared { .. }))
            || matches!(r.phase, ui::ExportPhase::Failed(_)))
    })
    .await;
    let ui::Screen::Review(prepared) = prepared.screen else {
        return Err("prepared additions review absent".into());
    };
    let Some(ui::AdditionsPreparation::Prepared {
        policy: actual,
        audience,
        start_available,
        ..
    }) = &prepared.additions
    else {
        return Err("actual additions preparation failed".into());
    };
    check(
        prepared.id == selected.id
            && prepared.key == selected.key
            && prepared.phase == ui::ExportPhase::Ready
            && prepared.cancel_available
            && !prepared.start_available
            && *start_available
            && *actual == policy
            && audience.current
            && audience.prospective
            && !audience.armed
            && audience.new_file_only
            && audience.policy.policy.as_ref() == Some(&policy)
            && audience
                .accounts
                .iter()
                .any(|row| row.account == selected.key.account_id && row.can_add_new_files)
            && audience.accounts.iter().any(|row| {
                row.account == visitor_account && row.can_add_new_files == visitor_can_add
            }),
        "prepared additions did not retain explicit consent and actual upper permission ceiling",
    )?;
    unpublished(visitor, &prepared.key).await?;
    let journal = upload_journal(config)?;
    check(
        journal.get("retired").and_then(Value::as_bool) == Some(false),
        "prepared additions journal prematurely retired",
    )?;
    let name = journal
        .get("recovery_locator")
        .and_then(Value::as_str)
        .ok_or("prepared additions staging locator absent")?;
    let mut components = Path::new(name).components();
    check(
        matches!(components.next(), Some(std::path::Component::Normal(_)))
            && components.next().is_none(),
        "prepared additions locator is not one selected-root child",
    )?;
    let staging = source.join(name);
    check(
        std::fs::symlink_metadata(&staging)
            .map_err(|e| e.to_string())?
            .file_type()
            .is_dir(),
        "actual prepared private staging directory absent",
    )?;
    Ok((prepared, staging))
}
fn additions_retired(config: &Path, source: &Path, staging: &Path, bytes: &[u8]) -> Result<()> {
    let journal = upload_journal(config)?;
    check(
        journal.get("retired").and_then(Value::as_bool) == Some(true)
            && journal
                .get("consumed")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty),
        "empty additions lifecycle did not durably retire without invented receipts",
    )?;
    check(
        matches!(std::fs::symlink_metadata(staging), Err(error) if error.kind() == std::io::ErrorKind::NotFound),
        "original additions staging remains after retirement",
    )?;
    let entries = std::fs::read_dir(source)
        .map_err(|e| e.to_string())?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    check(
        entries.len() == 1
            && entries[0].file_name() == "Owned bytes.bin"
            && std::fs::read(source.join("Owned bytes.bin")).map_err(|e| e.to_string())? == bytes,
        "consent or cleanup changed the selected root's original file",
    )
}

async fn start_additions_selected(
    host_owner: &Arc<Controller>,
    visitor: &Client,
    visitor_account: &str,
    prepared: ui::Review,
) -> Result<ui::ShareKey> {
    let Some(ui::AdditionsPreparation::Prepared { confirmation, .. }) = prepared.additions else {
        return Err("original additions confirmation absent".into());
    };
    let additions_key = prepared.key;
    dispatch(
        host_owner,
        ui::Operation::StartAdditions {
            review: prepared.id,
            share: additions_key.clone(),
            confirmation,
        },
    )?;
    let started = observed(host_owner, |p| p.own.iter().any(|row| row.key == additions_key
        && row.phase == ui::ExportPhase::Sharing && row.additions.is_some())
        || matches!(&p.screen, ui::Screen::Review(r) if matches!(r.phase, ui::ExportPhase::Failed(_)))).await;
    check(
        started.own.iter().any(|row| {
            row.key == additions_key
                && row.stop_available
                && row.additions.as_ref().is_some_and(|audience| {
                    audience.current
                        && audience.armed
                        && !audience.prospective
                        && audience.new_file_only
                        && audience.accounts.iter().any(|account| {
                            account.account == additions_key.account_id && account.can_add_new_files
                        })
                        && audience.accounts.iter().any(|account| {
                            account.account == visitor_account && account.can_add_new_files
                        })
                })
        }),
        "explicit additions Start did not publish actual armed typed audience",
    )?;
    catalog(visitor, &additions_key, true).await?;
    // Observe the normal authenticated sidecar before the single caller
    // Open; an optional hint is not inferred from the read catalog alone.
    let expected_upload_profile =
        upload::UploadProfile::streaming_with_chunk_bytes(upload::STREAM_CHUNK_BYTES)
            .map_err(|e| e.to_string())?;
    loop {
        let offers = visitor
            .folder_upload_offers_with_chunk_limit(upload::STREAM_CHUNK_BYTES)
            .await
            .map_err(|e| e.to_string())?;
        if offers.iter().any(|offer| {
            offer.resource.key == additions_key.resource
                && offer.resource.public_key == additions_key.public_key
                && offer.descriptor.export_id == additions_key.export_id
                && offer.descriptor.export_revision == additions_key.revision
                && offer.descriptor.host_account == additions_key.account_id
                && offer.descriptor.host_device == additions_key.device_id
                && offer.descriptor.state == centeral_sdk::live_folder_catalog::ExportState::Active
                && offer.profile == expected_upload_profile
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(additions_key)
}

fn stopped_addition_receipt(
    expected_consumed: &[Value],
    caller_stopped: &Value,
    visitor_account: &str,
    interrupted_destination: &Path,
) -> Result<upload::Receipt> {
    let interrupted = expected_consumed
        .iter()
        .find(|row| row.get("session") == caller_stopped.get("session"))
        .ok_or("host Stop did not retain original held-Begin receipt")?;
    let interrupted_receipt: upload::Receipt = serde_json::from_value(
        interrupted
            .get("receipt")
            .cloned()
            .ok_or("host interrupted receipt absent")?,
    )
    .map_err(|e| e.to_string())?;
    let interrupted_profile = retained_upload_profile(interrupted)?;
    check(
        interrupted_profile == upload::UploadProfile::large_chunks(),
        "host receipt lost negotiated profile",
    )?;
    interrupted_receipt
        .validate_for(&interrupted_profile)
        .map_err(|e| e.to_string())?;
    check(
        interrupted.get("peer_account").and_then(Value::as_str) == Some(visitor_account)
            && Some(interrupted_receipt.operation)
                == caller_stopped.get("operation").and_then(Value::as_u64)
            && Some(&serde_json::to_value(&interrupted_receipt.intent).map_err(|e| e.to_string())?)
                == caller_stopped.get("intent")
            && interrupted_receipt.phase == upload::Phase::Cancelled
            && interrupted_receipt.bytes == 0
            && matches!(std::fs::symlink_metadata(interrupted_destination), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "host Stop did not cancel and consume the exact zero-byte held Begin without creating a file",
    )?;
    Ok(interrupted_receipt)
}

// Retain original admission and requester across the timed exercise. A lost
// reply never authorizes another session or a visitor-side Forget.
struct OwnedAddition {
    client: Arc<Client>,
    operation: SessionOperationId,
    requester: Option<upload::UploadRequester>,
}
impl OwnedAddition {
    async fn settle(&self) -> Result<()> {
        if let Some(session) = self
            .client
            .session_operation(self.operation.clone())
            .await
            .map_err(|e| e.to_string())?
            && !matches!(
                session.status,
                SessionStatus::Closed | SessionStatus::Rejected
            )
        {
            self.client
                .close_session(&session.id)
                .await
                .map_err(|e| e.to_string())?;
            let closed = self
                .client
                .session_operation(self.operation.clone())
                .await
                .map_err(|e| e.to_string())?
                .ok_or("original upload session disappeared before retirement")?;
            check(
                matches!(
                    closed.status,
                    SessionStatus::Closed | SessionStatus::Rejected
                ),
                "original upload session has not closed",
            )?;
        }
        // Fences uncertain Open even if it has not reached the Provider yet.
        self.client
            .retire_session_operations_through(&self.operation.namespace, self.operation.sequence)
            .await
            .map_err(|e| e.to_string())
    }
}
async fn open_addition(
    pair: &OwnedGoodputPair,
    owned: &mut OwnedAddition,
    key: &ui::ShareKey,
) -> Result<()> {
    let mut cursor = owned
        .client
        .poll_events(0, 512)
        .await
        .map_err(|e| e.to_string())?
        .last()
        .map_or(0, |event| event.sequence);
    let requested = owned
        .client
        .open_session_idempotent(
            owned.operation.clone(),
            Target::AccountDevice {
                public_key: key.account_id.clone(),
                device_id: key.device_id.clone(),
            },
            upload::PROTOCOL,
            SessionTransport::ReliableStream,
            BTreeMap::from([
                (
                    "centeral.live_folder.export_id".into(),
                    key.export_id.clone(),
                ),
                (
                    "centeral.live_folder.export_revision".into(),
                    key.revision.to_string(),
                ),
            ]),
        )
        .await
        .map_err(|e| e.to_string())?;
    let opened = loop {
        let mut found = None;
        for event in owned
            .client
            .wait_events(cursor, 128, Duration::from_millis(250))
            .await
            .map_err(|e| e.to_string())?
        {
            cursor = cursor.max(event.sequence);
            if let Event::SessionChanged(session) = &event.event
                && session.id == requested.id
            {
                check(
                    !matches!(
                        session.status,
                        SessionStatus::Closed | SessionStatus::Rejected
                    ),
                    "armed host rejected the original Member upload session",
                )?;
                if session.status == SessionStatus::Open {
                    found = Some(event);
                    break;
                }
            }
        }
        if let Some(event) = found {
            break event;
        }
    };
    let Event::SessionChanged(session) = &opened.event else {
        return Err("original upload Open event absent".into());
    };
    let context = upload::Context {
        registration: owned
            .client
            .app_registration_binding()
            .await
            .map_err(|e| e.to_string())?
            .ok_or("original upload registration absent")?,
        session: session.clone(),
        peer: owned
            .client
            .session_peer(&requested.id)
            .await
            .map_err(|e| e.to_string())?,
        export_id: key.export_id.clone(),
        export_revision: key.revision,
    };
    check(
        context.peer.account_public_key == key.account_id
            && context.peer.device_id == key.device_id,
        "upload session peer differs from the original armed host",
    )?;
    owned.requester = Some(
        upload::UploadRequester::adopt(pair.side(1)?.endpoint, context, opened)
            .await
            .map_err(|e| e.to_string())?,
    );
    Ok(())
}
async fn reject_mismatched_addition(owned: &OwnedAddition, key: &ui::ShareKey) -> Result<Value> {
    let mut requested_profile = upload::UploadProfile::streaming();
    let upload::UploadProfile::StreamV2 { limits } = &mut requested_profile else {
        unreachable!()
    };
    limits.max_file_bytes /= 2;
    let mut metadata = BTreeMap::from([
        (
            "centeral.live_folder.export_id".into(),
            key.export_id.clone(),
        ),
        (
            "centeral.live_folder.export_revision".into(),
            key.revision.to_string(),
        ),
    ]);
    requested_profile
        .bind_metadata(&mut metadata)
        .map_err(|e| e.to_string())?;
    let mut cursor = owned
        .client
        .poll_events(0, 512)
        .await
        .map_err(|e| e.to_string())?
        .last()
        .map_or(0, |event| event.sequence);
    let requested = owned
        .client
        .open_session_idempotent(
            owned.operation.clone(),
            Target::AccountDevice {
                public_key: key.account_id.clone(),
                device_id: key.device_id.clone(),
            },
            upload::PROTOCOL,
            SessionTransport::ReliableStream,
            metadata,
        )
        .await
        .map_err(|e| e.to_string())?;
    check(
        requested.status != SessionStatus::Open,
        "mismatched profile opened before host approval check",
    )?;
    let terminal = if matches!(
        requested.status,
        SessionStatus::Rejected | SessionStatus::Closed
    ) {
        requested.clone()
    } else {
        loop {
            let mut terminal = None;
            for event in owned
                .client
                .wait_events(cursor, 128, Duration::from_millis(250))
                .await
                .map_err(|e| e.to_string())?
            {
                cursor = cursor.max(event.sequence);
                if let Event::SessionChanged(session) = event.event
                    && session.id == requested.id
                {
                    check(
                        session.status != SessionStatus::Open,
                        "mismatched profile reached Open",
                    )?;
                    if matches!(
                        session.status,
                        SessionStatus::Rejected | SessionStatus::Closed
                    ) {
                        terminal = Some(session);
                        break;
                    }
                }
            }
            if let Some(session) = terminal {
                break session;
            }
        }
    };
    check(
        owned.requester.is_none(),
        "rejected profile acquired a payload requester",
    )?;
    owned.settle().await?;
    check(
        matches!(owned.client.session_operation(owned.operation.clone()).await,
        Err(centeral_sdk::Error::Rejected { code, .. }) if code == "operation_retired"),
        "rejected original session operation was not retired",
    )?;
    Ok(
        json!({"session":terminal.id,"operation":owned.operation,"requested_profile":requested_profile,
        "terminal":format!("{:?}",terminal.status),"never_opened":true,"source_capture_dispatched":false,
        "begin_dispatched":false,"original_operation_retired":true}),
    )
}

async fn addition_state(
    requester: &mut upload::UploadRequester,
    command: upload::Command,
) -> Result<upload::Receipt> {
    let response = requester
        .request(command, Duration::from_secs(120))
        .await
        .map_err(|e| e.to_string())?;
    let upload::Reply::State { receipt } = response.reply else {
        return Err("original upload State receipt absent".into());
    };
    receipt.validate().map_err(|e| e.to_string())?;
    Ok(receipt)
}

fn outbound_addition(config: &Path) -> Result<Value> {
    let bytes = std::fs::read(config.join("shared-folders-requester/operations.json"))
        .map_err(|e| e.to_string())?;
    let journal: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let records = journal
        .get("outbound_uploads")
        .and_then(Value::as_array)
        .ok_or("actual outbound additions journal absent")?;
    check(
        records.len() == 1,
        "outbound caller did not retain exactly its original operation",
    )?;
    Ok(records[0].clone())
}

#[derive(Clone, Copy)]
struct AdditionFile<'a> {
    local: &'a Path,
    destination: &'a Path,
    bytes: &'a [u8],
    existing: Option<&'a [u8]>,
}

// Drive the production caller, including source capture and receipt consumption.
// The separate manual session below continues to test host-side Stop obligations.
async fn prepare_add_file_selected(
    owner: &Arc<Controller>,
    key: &ui::ShareKey,
    file: AdditionFile<'_>,
    mut timing: Option<&mut AdditionTiming>,
) -> Result<ui::AddFile> {
    let AdditionFile {
        local,
        destination,
        bytes,
        existing,
    } = file;
    observed(owner, |p| {
        matches!(p.screen, ui::Screen::Overview) && p.refresh_available
    })
    .await;
    if let Some(timing) = timing.as_deref_mut() {
        timing.mark("refresh_dispatch");
    }
    dispatch(owner, ui::Operation::Refresh)?;
    observed(owner, |p| {
        p.available
            .iter()
            .any(|r| r.key == *key && r.browse_available)
    })
    .await;
    if let Some(timing) = timing.as_deref_mut() {
        timing.mark("check_dispatch");
    }
    dispatch(owner, ui::Operation::CheckAdditions(key.clone()))?;
    let checked = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::AddFile(r)
        if r.phase == ui::AddFilePhase::Ready || matches!(r.phase,
            ui::AddFilePhase::Failed(_) | ui::AddFilePhase::RecoveryRequired))
    })
    .await;
    let ui::Screen::AddFile(checked) = checked.screen else {
        return Err("actual Add-files check absent".into());
    };
    check(
        checked.key == *key
            && checked.phase == ui::AddFilePhase::Ready
            && checked.choose_available
            && checked.directory.as_deref() == Some(centeral_sdk::live_folder::ROOT_HANDLE)
            && checked.source.is_none()
            && checked.confirmation.is_none()
            && !checked.add_available,
        "actual Caps/List did not bind the original root before source choice",
    )?;
    if let Some(timing) = timing.as_deref_mut() {
        timing.mark("caps_list_ready");
        timing.mark("choose_dispatch");
    }
    dispatch(
        owner,
        ui::Operation::ChooseUpload {
            upload: checked.id,
            share: key.clone(),
        },
    )?;
    let selected = observed(owner, |p| matches!(&p.screen, ui::Screen::AddFile(r)
        if r.source.is_some() || matches!(r.phase, ui::AddFilePhase::Failed(_) | ui::AddFilePhase::RecoveryRequired))).await;
    let ui::Screen::AddFile(selected) = selected.screen else {
        return Err("actual captured source absent".into());
    };
    let source = selected
        .source
        .as_ref()
        .ok_or("joined source capture absent")?;
    check(
        selected.max_file_bytes == upload::MAX_RECEIVING_BYTES,
        "actual source choice did not use the live negotiated 64 MiB profile",
    )?;
    let name = local
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("fixture source name absent")?;
    let digest = hex::encode(Sha256::digest(bytes));
    check(
        selected.id == checked.id
            && selected.key == *key
            && selected.phase == ui::AddFilePhase::Ready
            && selected.add_available
            && !selected.cleanup_pending
            && source.name == name
            && source.size == bytes.len() as u64
            && source.sha256 == digest,
        "joined source capture or Add-file confirmation changed original bytes/identity",
    )?;
    match existing {
        Some(previous) => check(
            std::fs::read(destination).map_err(|e| e.to_string())? == previous,
            "source selection changed the existing host file before Add",
        )?,
        None => check(
            matches!(std::fs::symlink_metadata(destination), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "source selection created a host file before explicit Add",
        )?,
    }
    if let Some(timing) = timing {
        timing.mark("capture_joined_and_confirmable");
    }
    Ok(selected)
}

fn retained_upload_profile(saved: &Value) -> Result<upload::UploadProfile> {
    let profile = match saved.get("profile") {
        Some(value) => serde_json::from_value(value.clone()).map_err(|e| e.to_string())?,
        None => upload::UploadProfile::LegacyV1,
    };
    profile.validate().map_err(|e| e.to_string())?;
    Ok(profile)
}

async fn add_file_selected(
    owner: &Arc<Controller>,
    visitor: &Client,
    key: &ui::ShareKey,
    config: &Path,
    file: AdditionFile<'_>,
    timing: &mut AdditionTiming,
) -> Result<Value> {
    let selected = prepare_add_file_selected(owner, key, file, Some(&mut *timing)).await?;
    let AdditionFile {
        local,
        destination,
        bytes,
        existing,
    } = file;
    let name = local
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("fixture source name absent")?;
    let digest = hex::encode(Sha256::digest(bytes));
    let confirmation = selected
        .confirmation
        .ok_or("actual Add-file confirmation absent")?;
    timing.mark("add_dispatch");
    dispatch(
        owner,
        ui::Operation::AddFile {
            upload: selected.id,
            share: key.clone(),
            confirmation,
        },
    )?;
    let mut finished = owner.snapshot();
    loop {
        if let ui::Screen::AddFile(row) = &finished.screen {
            if row.id == selected.id && row.key == *key {
                timing.sample(row);
            }
            if matches!(
                row.phase,
                ui::AddFilePhase::Added { .. }
                    | ui::AddFilePhase::Conflict
                    | ui::AddFilePhase::Failed(_)
                    | ui::AddFilePhase::RecoveryRequired
            ) {
                break;
            }
        }
        finished = owner.observe(finished.revision).await;
    }
    let ui::Screen::AddFile(finished) = finished.screen else {
        return Err("actual Add-file result absent".into());
    };
    let expected_phase = if existing.is_some() {
        ui::AddFilePhase::Conflict
    } else {
        ui::AddFilePhase::Added {
            bytes: bytes.len() as u64,
        }
    };
    check(
        finished.id == selected.id
            && finished.key == *key
            && finished.phase == expected_phase
            && finished.close_available
            && !finished.cleanup_pending
            && !finished.add_available
            && !finished.get_available,
        "actual caller result lacks its exact terminal receipt and ordinary Forget",
    )?;
    timing.mark("terminal_and_forget_observed");
    let saved = outbound_addition(config)?;
    let receipt: upload::Receipt = serde_json::from_value(
        saved
            .get("receipt")
            .cloned()
            .ok_or("durable original caller receipt absent")?,
    )
    .map_err(|e| e.to_string())?;
    let profile = retained_upload_profile(&saved)?;
    check(
        profile == upload::UploadProfile::large_chunks(),
        "caller did not retain its negotiated larger-file profile",
    )?;
    let original_metadata: BTreeMap<String, String> = serde_json::from_value(
        saved
            .pointer("/session/metadata")
            .cloned()
            .ok_or("original caller profile metadata missing")?,
    )
    .map_err(|e| e.to_string())?;
    check(
        upload::UploadProfile::from_metadata(&original_metadata).map_err(|e| e.to_string())?
            == profile,
        "caller receipt profile differs from its original session marker",
    )?;
    check(
        visitor
            .app_registration_binding()
            .await
            .map_err(|e| e.to_string())?
            .is_some_and(|binding| {
                binding.app.protocols.len() == 2
                    && binding.app.protocols.iter().any(|p| p == PROTOCOL)
                    && binding.app.protocols.iter().any(|p| p == upload::PROTOCOL)
            }),
        "larger-file caller changed the shared legacy application protocol set",
    )?;
    receipt.validate_for(&profile).map_err(|e| e.to_string())?;
    let operation: SessionOperationId = serde_json::from_value(
        saved
            .get("session_operation")
            .cloned()
            .ok_or("durable original caller session operation absent")?,
    )
    .map_err(|e| e.to_string())?;
    let session = saved
        .pointer("/session/id")
        .and_then(Value::as_str)
        .ok_or("caller session absent")?;
    check(
        saved.get("operation").and_then(Value::as_u64) == Some(receipt.operation)
            && saved.get("intent")
                == Some(&serde_json::to_value(&receipt.intent).map_err(|e| e.to_string())?)
            && saved.get("export_id").and_then(Value::as_str) == Some(key.export_id.as_str())
            && saved.get("export_revision").and_then(Value::as_u64) == Some(key.revision)
            && saved
                .pointer("/peer/account_public_key")
                .and_then(Value::as_str)
                == Some(key.account_id.as_str())
            && saved.pointer("/peer/device_id").and_then(Value::as_str)
                == Some(key.device_id.as_str())
            && saved.pointer("/session/protocol").and_then(Value::as_str)
                == Some(profile.protocol())
            && receipt.intent.parent == centeral_sdk::live_folder::ROOT_HANDLE
            && receipt.intent.name == name
            && receipt.intent.size == bytes.len() as u64
            && receipt.intent.sha256 == digest
            && receipt.phase
                == if existing.is_some() {
                    upload::Phase::Conflict
                } else {
                    upload::Phase::Committed
                }
            && saved.get("forgotten").and_then(Value::as_bool) == Some(true)
            && saved.get("not_admitted").and_then(Value::as_bool) == Some(false),
        "durable caller receipt does not match original session/export/intent/terminal acknowledgement",
    )?;
    if existing.is_none() {
        check(
            receipt.bytes == bytes.len() as u64 && receipt.sha256 == digest,
            "Added was published without complete matching committed bytes/digest",
        )?;
    }
    check(
        std::fs::read(destination).map_err(|e| e.to_string())? == existing.unwrap_or(bytes)
            && std::fs::read(local).map_err(|e| e.to_string())? == bytes,
        "production Add-file caller overwrote the host conflict or changed captured source bytes",
    )?;
    if existing.is_none() {
        timing.committed_verified = true;
    }
    timing.mark("close_dispatch");
    dispatch(
        owner,
        ui::Operation::CloseUpload {
            upload: finished.id,
            share: key.clone(),
        },
    )?;
    observed(owner, |p| {
        matches!(p.screen, ui::Screen::Overview) && p.refresh_available
    })
    .await;
    let settled = outbound_addition(config)?;
    let retired = matches!(visitor.session_operation(operation.clone()).await,
        Err(centeral_sdk::Error::Rejected { code, .. }) if code == "operation_retired");
    check(
        settled.get("receipt") == saved.get("receipt")
            && settled.get("session_operation") == saved.get("session_operation")
            && settled.get("session_retired").and_then(Value::as_bool) == Some(true)
            && settled.get("forgotten").and_then(Value::as_bool) == Some(true)
            && retired
            && owner.snapshot().addition_recovery.is_empty(),
        "ordinary caller Close lost receipt identity or retained original session/recovery work",
    )?;
    timing.mark("original_session_retired");
    Ok(
        json!({"receipt":receipt,"session":session,"session_operation":operation,
        "production_controller_caller":true,"source_capture_joined":true,
        "terminal_receipt_durable_before_forget":true,"ordinary_session_close_observed":true,
        "existing_file_preserved":existing.is_some(),"local_source_unchanged":true}),
    )
}

async fn stop_pending_addition(
    pair: &OwnedGoodputPair,
    owner: &Arc<Controller>,
    visitor: &Client,
    key: &ui::ShareKey,
    config: &Path,
    file: AdditionFile<'_>,
) -> Result<Value> {
    let selected = prepare_add_file_selected(owner, key, file, None).await?;
    // Hold only the successful Begin reply: AddFile's fresh Capabilities recheck
    // must complete normally before its original upload can reach this barrier.
    let hold = pair.service(0)?.hold_folder_upload_begin_reply_for_test()?;
    dispatch(
        owner,
        ui::Operation::AddFile {
            upload: selected.id,
            share: key.clone(),
            confirmation: selected
                .confirmation
                .ok_or("held Add-file confirmation absent")?,
        },
    )?;
    hold.reached().await;
    let pending = outbound_addition(config)?;
    let session = pending
        .pointer("/session/id")
        .and_then(Value::as_str)
        .ok_or("held caller session absent")?;
    let operation: SessionOperationId = serde_json::from_value(
        pending
            .get("session_operation")
            .cloned()
            .ok_or("held caller admission absent")?,
    )
    .map_err(|e| e.to_string())?;
    let intent: upload::Intent = serde_json::from_value(
        pending
            .get("intent")
            .cloned()
            .ok_or("held caller intent absent")?,
    )
    .map_err(|e| e.to_string())?;
    let profile = retained_upload_profile(&pending)?;
    check(
        profile == upload::UploadProfile::large_chunks(),
        "held Begin lost its original negotiated profile",
    )?;
    intent.validate_for(&profile).map_err(|e| e.to_string())?;
    check(
        pending.get("receipt").is_some_and(Value::is_null)
            && pending.get("forgotten").and_then(Value::as_bool) == Some(false)
            && pending.get("not_admitted").and_then(Value::as_bool) == Some(false)
            && intent.size == file.bytes.len() as u64
            && intent.sha256 == hex::encode(Sha256::digest(file.bytes))
            && pending.get("export_id").and_then(Value::as_str) == Some(key.export_id.as_str())
            && pending.get("export_revision").and_then(Value::as_u64) == Some(key.revision),
        "held original Begin lacks durable matching admission or invented a result before reply",
    )?;
    let open = visitor
        .session_operation(operation.clone())
        .await
        .map_err(|e| e.to_string())?
        .ok_or("held original session admission absent")?;
    check(
        open.id == session
            && open.status == SessionStatus::Open
            && matches!(&owner.snapshot().screen, ui::Screen::AddFile(row)
            if row.id == selected.id && row.key == *key && row.cleanup_pending
                && matches!(row.phase, ui::AddFilePhase::Sending { bytes: 0, .. })),
        "original held reply did not leave its open caller session awaiting a result",
    )?;
    owner.request_stop();
    let closure = loop {
        let closure = owner.join().await;
        if closure.can_release_current_owner() {
            break closure;
        }
        check(
            closure.errors.is_empty(),
            "held original caller failed to join its owned jobs",
        )?;
    };
    let recovery = config.join("shared-folders-requester/operations.json");
    let recovery_report = format!(
        "Historical additions recovery retained at {}",
        recovery.display()
    );
    let retained = outbound_addition(config)?;
    let retired = matches!(visitor.session_operation(operation.clone()).await,
        Err(centeral_sdk::Error::Rejected { code, .. }) if code == "operation_retired");
    check(
        closure.tasks_joined
            && closure.local_io_joined
            && closure.sessions_settled
            && closure.cleanup_pending
            && !closure.fully_closed()
            && closure.retained_recovery.as_ref() == Some(&recovery)
            && closure.errors.as_slice() == std::slice::from_ref(&recovery_report)
            && retained.get("session") == pending.get("session")
            && retained.get("session_operation") == pending.get("session_operation")
            && retained.get("operation") == pending.get("operation")
            && retained.get("intent") == pending.get("intent")
            && retained.get("profile") == pending.get("profile")
            && retained.get("receipt").is_some_and(Value::is_null)
            && retained.get("forgotten").and_then(Value::as_bool) == Some(false)
            && retained.get("not_admitted").and_then(Value::as_bool) == Some(false)
            && retained.get("session_retired").and_then(Value::as_bool) == Some(true)
            && retired,
        "Stop did not join original caller/session while preserving exact uncertain remote result",
    )?;
    check(
        matches!(std::fs::symlink_metadata(file.destination), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            && std::fs::read(file.local).map_err(|e| e.to_string())? == file.bytes,
        "held Begin Stop created a host file or changed the selected local source",
    )?;
    // Local Close may settle the SDK await while the remote reply is still held.
    // Release only after proving those local facts; host Stop below joins remote IO.
    hold.release();
    Ok(
        json!({"session":session,"session_operation":operation,"operation":pending.get("operation"),
        "intent":intent,"retained_recovery":recovery,"local_tasks_joined_before_reply_release":true,
        "open_session_pending_at_held_reply_checkpoint":true,"completion_interrupted_by_original_close":true,
        "local_session_retired":true,"remote_result_unknown_retained":true,
        "remote_join_claimed_before_host_stop":false,"automatic_forget_sent":false}),
    )
}

// Existing original-host Client and actual controller share one retained Provider.
// The independent Client update below is a normal same-owner concurrent policy change.
async fn manage_policy(
    owner: &Arc<Controller>,
    host: &Client,
    key: &ui::ShareKey,
    visitor_account: &str,
    saved_copy: &Path,
    expected_bytes: &[u8],
) -> Result<Value> {
    let registration = host
        .app_registration_binding()
        .await
        .map_err(|e| e.to_string())?
        .ok_or("actual host registration absent")?;
    registration.validate_for(APP).map_err(|e| e.to_string())?;
    check(
        registration.account_public_key == key.account_id,
        "host registration changed account",
    )?;
    let target = FolderPolicyTarget {
        provider_instance: registration.provider_instance,
        export_id: key.export_id.clone(),
        export_revision: key.revision,
    };
    let before = host
        .folder_policy(target.clone())
        .await
        .map_err(|e| e.to_string())?;
    before.validate().map_err(|e| e.to_string())?;
    check(
        before.scope.target == target
            && before.scope.account == key.account_id
            && before.scope.device == key.device_id
            && before.scope.resource == key.resource
            && before.scope.public_key == key.public_key,
        "actual policy scope differs from retained export",
    )?;
    manage_ready(owner, key).await?;
    dispatch(owner, ui::Operation::ManageAccess(key.clone()))?;
    let opened = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Review(r)
        if r.access.is_some() || matches!(r.phase, ui::ExportPhase::Failed(_)))
    })
    .await;
    let ui::Screen::Review(opened) = opened.screen else {
        return Err("actual Manage review absent".into());
    };
    let ui::ReviewPurpose::ManageAccess {
        editor,
        preview: None,
        recovery: false,
        ..
    } = opened.purpose
    else {
        return Err("actual editor identity absent".into());
    };
    check(
        opened.phase == ui::ExportPhase::Ready && opened.key == *key,
        "actual Manage review is not ready for its original export",
    )?;
    let narrowed = account_policy(&key.account_id, None);
    dispatch(
        owner,
        ui::Operation::PreviewAccess {
            review: opened.id,
            share: key.clone(),
            policy: narrowed.clone(),
        },
    )?;
    let previewed = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Review(r)
        if r.id != opened.id || matches!(r.phase, ui::ExportPhase::Failed(_)))
    })
    .await;
    let ui::Screen::Review(previewed) = previewed.screen else {
        return Err("actual managed preview absent".into());
    };
    let ui::ReviewPurpose::ManageAccess {
        editor: same_editor,
        preview: Some(preview),
        recovery: false,
        apply_available: true,
    } = previewed.purpose
    else {
        return Err("managed preview did not admit one explicit Apply".into());
    };
    check(
        same_editor == editor && previewed.key == *key,
        "Preview replaced the original editor or export",
    )?;
    check(
        host.folder_policy(target.clone())
            .await
            .map_err(|e| e.to_string())?
            == before,
        "active Preview changed policy before Apply",
    )?;
    dispatch(
        owner,
        ui::Operation::ApplyAccess {
            review: previewed.id,
            share: key.clone(),
            preview,
        },
    )?;
    let applied = observed(owner, |p| matches!(p.screen, ui::Screen::Overview)
        || matches!(&p.screen, ui::Screen::Review(r) if matches!(r.phase, ui::ExportPhase::Failed(_)))).await;
    check(
        matches!(applied.screen, ui::Screen::Overview)
            && applied.own.iter().any(|row| {
                row.key == *key && row.phase == ui::ExportPhase::Sharing && row.stop_available
            }),
        "Apply did not retain the active original export",
    )?;
    let updated = host
        .folder_policy(target.clone())
        .await
        .map_err(|e| e.to_string())?;
    updated.validate().map_err(|e| e.to_string())?;
    check(
        updated.scope == before.scope
            && updated.revision > before.revision
            && updated.policy.as_ref() == Some(&narrowed)
            && updated
                .audience
                .iter()
                .any(|row| row.account == visitor_account && !row.effective.read),
        "actual Apply did not persist exact narrowed access",
    )?;
    check(
        std::fs::read(saved_copy).map_err(|e| e.to_string())? == expected_bytes,
        "policy Apply changed an already committed copy",
    )?;

    manage_ready(owner, key).await?;
    dispatch(owner, ui::Operation::ManageAccess(key.clone()))?;
    let opened = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Review(r)
        if r.access.is_some() || matches!(r.phase, ui::ExportPhase::Failed(_)))
    })
    .await;
    let ui::Screen::Review(opened) = opened.screen else {
        return Err("second actual editor absent".into());
    };
    let ui::ReviewPurpose::ManageAccess {
        editor: stale_editor,
        preview: None,
        recovery: false,
        ..
    } = opened.purpose
    else {
        return Err("second editor identity absent".into());
    };
    check(
        stale_editor != editor,
        "a new Manage reused the completed editor identity",
    )?;
    let restoring = account_policy(&key.account_id, Some(visitor_account));
    dispatch(
        owner,
        ui::Operation::PreviewAccess {
            review: opened.id,
            share: key.clone(),
            policy: restoring,
        },
    )?;
    let previewed = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Review(r)
        if r.id != opened.id || matches!(r.phase, ui::ExportPhase::Failed(_)))
    })
    .await;
    let ui::Screen::Review(previewed) = previewed.screen else {
        return Err("second managed preview absent".into());
    };
    let ui::ReviewPurpose::ManageAccess {
        editor: same_editor,
        preview: Some(preview),
        recovery: false,
        apply_available: true,
    } = previewed.purpose
    else {
        return Err("second preview not actionable".into());
    };
    check(
        same_editor == stale_editor,
        "second Preview replaced editor identity",
    )?;
    let concurrent = host
        .preview_folder_policy(FolderPolicyPreviewRequest {
            target: target.clone(),
            policy: narrowed.clone(),
        })
        .await
        .map_err(|e| e.to_string())?;
    concurrent.validate().map_err(|e| e.to_string())?;
    check(
        concurrent.update.scope == updated.scope
            && concurrent.update.expected_revision == updated.revision,
        "independent normal update did not use the current exact policy",
    )?;
    let concurrent = host
        .update_folder_policy(concurrent.update)
        .await
        .map_err(|e| e.to_string())?;
    concurrent.validate().map_err(|e| e.to_string())?;
    check(
        concurrent.revision > updated.revision && concurrent.policy.as_ref() == Some(&narrowed),
        "concurrent normal update failed to advance the exact policy",
    )?;
    dispatch(
        owner,
        ui::Operation::ApplyAccess {
            review: previewed.id,
            share: key.clone(),
            preview,
        },
    )?;
    let recovery = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Review(r)
        if matches!(r.phase, ui::ExportPhase::Failed(_)))
    })
    .await;
    let ui::Screen::Review(recovery) = recovery.screen else {
        return Err("stale Apply recovery absent".into());
    };
    check(
        recovery.phase == ui::ExportPhase::Failed(ui::Issue::Changed)
            && matches!(recovery.purpose, ui::ReviewPurpose::ManageAccess {
            editor: current, recovery: true, apply_available: false, .. } if current == stale_editor),
        "stale Apply did not preserve the editor for explicit current-policy review",
    )?;
    let after_failure = host
        .folder_policy(target.clone())
        .await
        .map_err(|e| e.to_string())?;
    check(
        after_failure.revision == concurrent.revision && after_failure.policy == concurrent.policy,
        "stale Apply replayed or replaced the newer policy",
    )?;
    dispatch(
        owner,
        ui::Operation::ReloadAccess {
            review: recovery.id,
            share: key.clone(),
        },
    )?;
    let reloaded = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Review(r)
        if r.id != recovery.id || matches!(r.phase, ui::ExportPhase::Failed(_))
            || (r.phase == ui::ExportPhase::Ready
            && matches!(r.purpose, ui::ReviewPurpose::ManageAccess { recovery: false, .. })))
    })
    .await;
    let ui::Screen::Review(reloaded) = reloaded.screen else {
        return Err("explicit Reload review absent".into());
    };
    check(
        reloaded.phase == ui::ExportPhase::Ready
            && reloaded
                .access
                .as_ref()
                .is_some_and(|choices| choices.policy == narrowed)
            && matches!(reloaded.purpose, ui::ReviewPurpose::ManageAccess {
            editor: current, preview: None, recovery: false, apply_available: false } if current == stale_editor),
        "Reload did not retain the editor and Get the newer policy without automatic Apply",
    )?;
    dispatch(
        owner,
        ui::Operation::CancelAccess {
            review: reloaded.id,
            editor: stale_editor,
            share: key.clone(),
        },
    )?;
    let cancelled = observed(owner, |p| matches!(p.screen, ui::Screen::Overview)).await;
    check(
        cancelled.own.iter().any(|row| {
            row.key == *key && row.phase == ui::ExportPhase::Sharing && row.stop_available
        }),
        "Cancel access stopped or replaced the export",
    )?;
    let final_policy = host
        .folder_policy(target)
        .await
        .map_err(|e| e.to_string())?;
    check(
        final_policy.revision == concurrent.revision && final_policy.policy == concurrent.policy,
        "Cancel access mutated the current policy",
    )?;
    check(
        std::fs::read(saved_copy).map_err(|e| e.to_string())? == expected_bytes,
        "policy recovery changed an already committed copy",
    )?;
    Ok(
        json!({"actual_manage_preview_apply":true,"preview_policy_unchanged_before_apply":true,
        "narrowed_effective_visitor_read":true,"stale_cas_rejected":true,"explicit_reload_got_current_policy":true,
        "stable_editor_across_preview_recovery_reload":true,"cancel_kept_export_sharing":true,
        "saved_copy_preserved":true,"policy_revisions":[before.revision,updated.revision,concurrent.revision]}),
    )
}

async fn manage_ready(owner: &Controller, key: &ui::ShareKey) -> Result<()> {
    let mut current = owner.snapshot();
    loop {
        let failed = match &current.catalog {
            ui::CatalogState::Failed(issue) => Some(*issue),
            _ => match &current.screen {
                ui::Screen::Review(review) => match review.phase {
                    ui::ExportPhase::Failed(issue) => Some(issue),
                    _ => None,
                },
                _ => None,
            },
        };
        if let Some(issue) = failed {
            return Err(format!("Manage readiness failed: {}", issue_label(issue)));
        }
        let mut matching = current.own.iter().filter(|row| row.key == *key);
        let row = matching.next();
        check(
            matching.next().is_none(),
            "Manage readiness found duplicate original rows",
        )?;
        if let Some(row) = row {
            if let ui::ExportPhase::Failed(issue) = row.phase {
                return Err(format!("Manage readiness failed: {}", issue_label(issue)));
            }
            if matches!(
                row.phase,
                ui::ExportPhase::Stopping | ui::ExportPhase::Stopped
            ) {
                return Err("Manage readiness lost the active original export".into());
            }
            if matches!(current.screen, ui::Screen::Overview) && row.manage_access_available {
                return Ok(());
            }
        }
        // The existing outer exercise deadline bounds this observation. Never
        // retry a rejected dispatch or replace its original export.
        let next = owner.observe(current.revision).await;
        check(
            next.revision > current.revision,
            "Manage readiness ended without a newer controller observation",
        )?;
        current = next;
    }
}

async fn catalog(visitor: &Client, key: &ui::ShareKey, active: bool) -> Result<()> {
    loop {
        let rows = visitor.folder_exports().await.map_err(|e| e.to_string())?;
        for row in &rows {
            row.validate().map_err(|e| e.to_string())?;
        }
        let found = rows.iter().any(|r| {
            r.resource.key == key.resource
                && r.resource.public_key == key.public_key
                && r.descriptor.export_id == key.export_id
                && r.descriptor.export_revision == key.revision
                && r.descriptor.host_account == key.account_id
                && r.descriptor.host_device == key.device_id
                && r.descriptor.state == centeral_sdk::live_folder_catalog::ExportState::Active
        });
        if found == active {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
async fn selected_item(
    owner: &Arc<Controller>,
    key: &ui::ShareKey,
    expected: &[u8],
) -> Result<(ui::Listing, centeral_sdk::live_folder::FolderEntry)> {
    observed(owner, |p| p.refresh_available).await;
    dispatch(owner, ui::Operation::Refresh)?;
    observed(owner, |p| {
        p.available
            .iter()
            .any(|r| r.key == *key && r.browse_available)
    })
    .await;
    dispatch(owner, ui::Operation::Browse(key.clone()))?;
    let view = observed(owner, |p| {
        matches!(&p.screen, ui::Screen::Browse(r)
        if r.state == ui::CatalogState::Ready && r.save_copy_available && !r.entries.is_empty())
    })
    .await;
    let ui::Screen::Browse(listing) = view.screen else {
        return Err("actual browser absent".into());
    };
    let item = listing
        .entries
        .iter()
        .find(|e| e.name == "Owned bytes.bin")
        .ok_or("actual listed file absent")?
        .clone();
    check(
        item.size == Some(expected.len() as u64),
        "catalog item size differs",
    )?;
    Ok((listing, item))
}

async fn copy_selected(
    owner: &Arc<Controller>,
    key: &ui::ShareKey,
    destination: &Path,
    expected: &[u8],
    previous_receipts: usize,
) -> Result<Value> {
    let (listing, item) = selected_item(owner, key, expected).await?;
    dispatch(
        owner,
        ui::Operation::SaveCopy {
            listing: listing.id,
            share: key.clone(),
            item,
        },
    )?;
    let committed = observed(owner, |p| matches!(&p.screen, ui::Screen::Browse(r)
        if r.copy.as_ref().is_some_and(|c| matches!(c.phase, ui::CopyPhase::Committed { .. }) && !c.cleanup_pending)
        && r.back_available)).await;
    let ui::Screen::Browse(listing) = committed.screen else {
        return Err("committed browser absent".into());
    };
    let copy = listing
        .copy
        .as_ref()
        .ok_or("actual copy projection absent")?;
    let digest = hex::encode(Sha256::digest(expected));
    check(
        matches!(&copy.phase, ui::CopyPhase::Committed { destination: name, bytes, sha256 }
        if name == &destination.display().to_string() && *bytes == expected.len() as u64 && sha256 == &digest),
        "committed UI does not match actual requested destination/digest",
    )?;
    check(
        std::fs::read(destination).map_err(|e| e.to_string())? == expected,
        "actual destination bytes differ",
    )?;
    let receipts = owner.owned_joined_receipts();
    check(
        receipts.len() == previous_receipts + 1,
        "missing actual joined DestinationReceipt",
    )?;
    let receipt = receipts.last().ok_or("joined receipt absent")?;
    check(
        receipt.bytes == expected.len() as u64
            && receipt.sha256 == digest
            && receipt.identity.context.export_id == key.export_id
            && receipt.identity.context.export_revision == key.revision
            && receipt.identity.context.peer.account_public_key == key.account_id
            && receipt.identity.context.peer.device_id == key.device_id
            && !receipt.remote_cleanup_observed,
        "joined receipt lost original source identity or invented remote join",
    )?;
    let evidence = json!({"joined_destination_receipt": receipt, "destination": destination,
        "actual_bytes_equal": true, "source_eof_and_digest_validated_by_receive_copy": true,
        "ui_committed_after_actual_join": true, "local_copy_cleanup_observed": !copy.cleanup_pending,
        "remote_worker_join_claimed": false});
    dispatch(
        owner,
        ui::Operation::LeaveBrowser {
            listing: listing.id,
            share: key.clone(),
        },
    )?;
    observed(owner, |p| {
        matches!(p.screen, ui::Screen::Overview) && p.refresh_available
    })
    .await;
    Ok(evidence)
}
fn picker_rejections(
    folder: bool,
) -> Vec<(
    bool,
    std::result::Result<Option<std::path::PathBuf>, managed_folder_picker::ChooserFailure>,
)> {
    use ashpd::{Error, PortalError, desktop::ResponseError};
    [
        Error::Response(ResponseError::Cancelled),
        Error::Portal(PortalError::NotAllowed("private-backend-payload".into())),
        Error::NoResponse,
    ]
    .into_iter()
    .map(|error| {
        (
            folder,
            managed_folder_picker::shared_picker_error_fixture(folder, error),
        )
    })
    .collect()
}

async fn rejected_folder_choices(owner: &Arc<Controller>, host: &Client) -> Result<()> {
    let resources = host.list_resources().await.map_err(|e| e.to_string())?;
    let trace = owner.owned_picker_trace();
    for expected_issue in [None, Some(ui::Issue::Io), Some(ui::Issue::Io)] {
        let before = owner.snapshot();
        let expected_catalog =
            expected_issue.map_or_else(|| before.catalog.clone(), ui::CatalogState::Failed);
        dispatch(owner, ui::Operation::ChooseFolder)?;
        let current = observed(owner, |p| {
            p.revision > before.revision && p.choose_available && p.catalog == expected_catalog
        })
        .await;
        check(
            current.own == before.own && current.available == before.available,
            "cancelled or failed chooser replaced the existing catalogue rows",
        )?;
        check(
            matches!(current.screen, ui::Screen::Overview) && current.own.is_empty(),
            "failed picker created a root review/export",
        )?;
        check(
            owner.owned_picker_trace().effect_starts == trace.effect_starts,
            "failed picker attempted registration/review/copy/destination effect",
        )?;
        check(
            host.list_resources().await.map_err(|e| e.to_string())? == resources,
            "failed picker changed resource registration",
        )?;
    }
    Ok(())
}

async fn rejected_copy_choices(
    owner: &Arc<Controller>,
    key: &ui::ShareKey,
    destination: &Path,
    expected_bytes: &[u8],
) -> Result<()> {
    for expected_issue in [ui::Issue::Cancelled, ui::Issue::Io, ui::Issue::Io] {
        let (listing, item) = selected_item(owner, key, expected_bytes).await?;
        let trace = owner.owned_picker_trace();
        let original_operation = trace
            .admitted_sessions
            .last()
            .ok_or("original browser operation absent")?
            .clone();
        dispatch(
            owner,
            ui::Operation::SaveCopy {
                listing: listing.id,
                share: key.clone(),
                item,
            },
        )?;
        let result = observed(owner, |p| {
            matches!(&p.screen, ui::Screen::Browse(r)
            if r.back_available && r.copy.as_ref().is_some_and(|c| !c.cleanup_pending
                && c.phase == ui::CopyPhase::Failed(expected_issue)))
        })
        .await;
        let ui::Screen::Browse(current) = result.screen else {
            return Err("original browser lost".into());
        };
        check(
            current.id == listing.id && current.share == listing.share,
            "picker cleanup replaced the original browser identity",
        )?;
        let after = owner.owned_picker_trace();
        check(
            after.effect_starts == trace.effect_starts,
            "failed picker attempted registration/review/OpenCopy/destination create",
        )?;
        check(
            after.retired_sessions.len() == trace.retired_sessions.len() + 1
                && after.retired_sessions.last() == Some(&original_operation)
                && owner.owned_picker_cleanup_complete(),
            "original session retirement or owned close jobs did not finish",
        )?;
        check(
            owner.owned_joined_receipts().is_empty()
                && std::fs::read_dir(destination)
                    .map_err(|e| e.to_string())?
                    .next()
                    .is_none(),
            "failed picker opened/wrote a destination or invented a commit",
        )?;
        dispatch(
            owner,
            ui::Operation::LeaveBrowser {
                listing: current.id,
                share: current.share,
            },
        )?;
        observed(owner, |p| {
            matches!(p.screen, ui::Screen::Overview) && p.refresh_available
        })
        .await;
    }
    Ok(())
}

async fn stop_selected(owner: &Arc<Controller>, key: &ui::ShareKey) -> Result<()> {
    dispatch(owner, ui::Operation::Stop(key.clone()))?;
    observed(owner, |p| {
        p.choose_available
            && p.own.iter().any(|r| {
                r.key == *key
                    && r.phase == ui::ExportPhase::Stopped
                    && r.io_joined
                    && r.provider_outputs_settled
                    && !r.cleanup_pending
            })
    })
    .await;
    Ok(())
}
fn save(path: &Path, value: &Value) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.write_all(&serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    file.write_all(b"\n").map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    std::fs::File::open(path.parent().ok_or("receipt parent absent")?)
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real retained Shared folders Controller pair; coordinator dispatch only"]
async fn actual_controller_save_copy_and_stop_retain_original_owners() {
    controller_case(ControllerCase::FullFlow).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real retained Shared folders held-Begin Stop pair; coordinator dispatch only"]
async fn actual_controller_stop_during_held_begin_retains_original_owners() {
    controller_case(ControllerCase::HeldBeginStop).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real retained one-operation upload attribution pair; coordinator dispatch only"]
async fn actual_controller_one_addition_reports_matched_chunk_attribution() {
    controller_case(ControllerCase::UploadAttribution).await;
}

#[derive(Clone, Copy)]
enum ControllerCase {
    FullFlow,
    HeldBeginStop,
    UploadAttribution,
}

impl ControllerCase {
    fn name(self) -> &'static str {
        match self {
            Self::FullFlow => "full-flow",
            Self::HeldBeginStop => "held-begin-stop",
            Self::UploadAttribution => "one-addition-attribution",
        }
    }
}

async fn controller_case(case: ControllerCase) {
    // Only the selected ignored measurement process installs the metric collector.
    // Installation must succeed before any fixture resources or tasks exist.
    let transfer_observation = match case {
        ControllerCase::FullFlow => Some(
            transfer_observation::Collector::install()
                .expect("install isolated full-flow transfer metric collector"),
        ),
        ControllerCase::HeldBeginStop => None,
        ControllerCase::UploadAttribution => Some(
            transfer_observation::Collector::install_attribution()
                .expect("install isolated one-addition attribution collector"),
        ),
    };
    let mut pair = OwnedGoodputPair::new().expect("retained owned pair");
    let root = pair.root().to_path_buf();
    let (started_name, report_name) = match case {
        ControllerCase::FullFlow => (
            "shared-folders-controller-started.json",
            "shared-folders-controller-result.json",
        ),
        ControllerCase::HeldBeginStop => (
            "shared-folders-held-begin-started.json",
            "shared-folders-held-begin-result.json",
        ),
        ControllerCase::UploadAttribution => (
            "shared-folders-attribution-started.json",
            "shared-folders-attribution-result.json",
        ),
    };
    // This functional case sends two 16 MiB+1 encrypted, durable additions.
    // Unoptimized runs on the bounded build host take over a minute for
    // each. Keep every byte/receipt/cleanup assertion and the optimized deadline.
    let exercise_seconds = if matches!(case, ControllerCase::FullFlow) && cfg!(debug_assertions) {
        600
    } else {
        120
    };
    let report = root.join(report_name);
    eprintln!("shared_folders_controller_fixture={}", root.display());
    save(
        &root.join(started_name),
        &json!({"status":"STARTED_NOT_QUALIFIED","case":case.name(),
        "exercise_seconds":exercise_seconds,"debug_assertions":cfg!(debug_assertions),"cleanup_seconds":60,"report":report,"retained_fixture":root}),
    )
    .expect("retain original started receipt");
    let mut owners: Vec<Arc<Controller>> = Vec::new();
    let mut role_restore: Option<(Arc<Client>, String, String)> = None;
    let mut addition: Option<OwnedAddition> = None;
    let mut role_restored = false;
    let mut addition_settled = false;
    let mut stopped_caller_recovery: Option<PathBuf> = None;
    let mut expected_failed_review = None;
    let mut evidence = json!({});
    let mut last_phase = "before-exercise";
    let mut entered_phases: Vec<&'static str> = Vec::new();
    let timing_origin = Instant::now();
    let mut phase_times = Vec::new();
    let mut addition_timings: Vec<AdditionTiming> = Vec::new();
    let mut attribution_identity: Option<(String, u64)> = None;
    let mut handler_observation = None;
    let mut handler_expected: Option<(String, upload::Receipt)> = None;
    macro_rules! phase {
        ($name:literal) => {{ last_phase = $name; entered_phases.push($name);
            phase_times.push(json!({"phase":$name,"elapsed_us":timing_origin.elapsed().as_micros()}));
            if transfer_observation.is_some() {
                eprintln!("shared_folder_fixture_diagnostic={}", json!({
                    "schema":1,"event":"phase_entered","phase":$name,
                    "projection_scopes":diagnostic_controller_scopes(&owners)
                }));
            }
        }};
    }
    let exercise = AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(exercise_seconds), async {
        phase!("pair-setup");
        pair.setup_with_runtimes().await?;
        let left = pair.side(0)?;
        let right = pair.side(1)?;
        let visitor_account = right.account_id.clone();
        let host = Arc::new(pair.client(0, APP).await?);
        let visitor = Arc::new(pair.client(1, APP).await?);
        phase!("register-original-apps");
        for client in [&host, &visitor] {
            client
                .register_app("Shared folders", vec![PROTOCOL.into()])
                .await
                .map_err(|e| e.to_string())?;
        }
        phase!("initial-resource-grant");
        let resource = host
            .register_resource(
                "shared-folder",
                "Shared folder",
                ResourceKind::Hyperdrive,
                BTreeMap::new(),
            )
            .await
            .map_err(|e| e.to_string())?;
        let group = host
            .create_group("Owned read-only visitors")
            .await
            .map_err(|e| e.to_string())?;
        host.add_group_member(&group.id, &right.account_id, GroupRole::Spectator)
            .await
            .map_err(|e| e.to_string())?;
        host.share_resource(&group.id, &resource.key.resource_id)
            .await
            .map_err(|e| e.to_string())?;
        let legacy_before =
            serde_json::to_value(host.list_resources().await.map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        phase!("temporary-files");
        let source = root.join("selected-source");
        let destination = root.join("selected-destination");
        let interrupted_source = root.join("Interrupted requester.bin");
        let interrupted_bytes: Vec<u8> = (0..17001).map(|i| (i as u8).wrapping_mul(43)).collect();
        std::fs::write(&interrupted_source, &interrupted_bytes).map_err(|e| e.to_string())?;
        std::fs::create_dir(&source).map_err(|e| e.to_string())?;
        std::fs::create_dir(&destination).map_err(|e| e.to_string())?;
        let bytes: Vec<u8> = (0..8193).map(|i| (i as u8).wrapping_mul(31)).collect();
        std::fs::write(source.join("Owned bytes.bin"), &bytes).map_err(|e| e.to_string())?;
        phase!("attach-original-controllers");
        for (index, side, name) in [(0, left, "host-owner"), (1, right, "requester-owner")] {
            std::fs::create_dir(root.join(name)).map_err(|e| e.to_string())?;
            let owner = Controller::attach(
                Context {
                    account_id: side.account_id,
                    generation: 1,
                    endpoint: side.endpoint,
                    config_dir: root.join(name),
                },
                pair.runtime(index)?,
            );
            owners.push(owner);
        }
        phase!("host-attach");
        attached(&owners[0], "host", |p| p.choose_available).await?;
        phase!("requester-attach");
        attached(&owners[1], "requester", |p| p.refresh_available).await?;
        if matches!(case, ControllerCase::HeldBeginStop) {
            let host_owner = &owners[0];
            let visitor_owner = &owners[1];
            let host_config = root.join("host-owner");
            let visitor_config = root.join("requester-owner");
            host_owner.select_owned_outcomes(vec![(true, Ok(Some(source.clone())))]);
            visitor_owner.select_owned_outcomes(vec![(false, Ok(Some(interrupted_source.clone())))]);
            phase!("held-begin-explicit-additions-prepare-and-start");
            // Retain the same restoration obligation before the request can be uncertain.
            role_restore = Some((host.clone(), group.id.clone(), visitor_account.clone()));
            host.set_group_role(&group.id, &visitor_account, GroupRole::Member).await.map_err(|e| e.to_string())?;
            let (prepared, started_staging) = prepare_additions_selected(
                host_owner, &visitor, &visitor_account, &source, &host_config, true).await?;
            let additions_key = start_additions_selected(host_owner, &visitor, &visitor_account, prepared).await?;
            phase!("actual-requester-stop-during-held-begin-reply");
            let interrupted_destination = source.join("Interrupted requester.bin");
            let caller_stopped = stop_pending_addition(&pair, visitor_owner, &visitor, &additions_key,
                &visitor_config, AdditionFile { local: &interrupted_source, destination: &interrupted_destination,
                    bytes: &interrupted_bytes, existing: None }).await?;
            stopped_caller_recovery = Some(visitor_config.join("shared-folders-requester/operations.json"));
            phase!("stop-additions-original-owner");
            stop_selected(host_owner, &additions_key).await?;
            catalog(&visitor, &additions_key, false).await?;
            let journal = upload_journal(&host_config)?;
            let consumed = journal.get("consumed").and_then(Value::as_array)
                .ok_or("host Stop durable receipts absent")?;
            check(journal.get("retired").and_then(Value::as_bool) == Some(true) && consumed.len() == 1,
                "isolated host Stop did not consume exactly its original held Begin")?;
            let interrupted_receipt = stopped_addition_receipt(consumed, &caller_stopped,
                &visitor_account, &interrupted_destination)?;
            check(matches!(std::fs::symlink_metadata(&started_staging), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
                && std::fs::read_dir(&source).map_err(|e| e.to_string())?.count() == 1
                && std::fs::read(source.join("Owned bytes.bin")).map_err(|e| e.to_string())? == bytes,
                "isolated Stop retained staging or changed the original host file")?;
            check(serde_json::to_value(host.list_resources().await.map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())? == legacy_before,
                "isolated additions consent or Stop changed legacy resource records")?;
            phase!("exercise-complete");
            evidence = json!({"controller_path":true,"filesystem_adapter":true,"normal_host_pump":true,
                "prepared_stream_profile_observed_before_open":true,
                "requester_stop_held_begin":caller_stopped,"host_stop_cancelled_held_begin":interrupted_receipt,
                "controller_consumed_upload":consumed,"original_host_file_preserved":true,
                "historical_requester_result_retained":true,"copy_or_successful_upload_claim":false,
                "conflict_or_multiple_receipt_claim":false,"physical_lan_or_throughput_claim":false});
            return Ok::<(), String>(());
        }
        let addition_source = root.join("Requester additions.bin");
        let caller_bytes: Vec<u8> = (0..(upload::MAX_FILE_BYTES as usize + 1))
            .map(|i| (i as u8).wrapping_mul(43)).collect();
        std::fs::write(&addition_source, &caller_bytes).map_err(|e| e.to_string())?;
        if matches!(case, ControllerCase::UploadAttribution) {
            let host_owner = &owners[0];
            let visitor_owner = &owners[1];
            let host_config = root.join("host-owner");
            let visitor_config = root.join("requester-owner");
            host_owner.select_owned_outcomes(vec![(true, Ok(Some(source.clone())))]);
            visitor_owner.select_owned_outcomes(vec![(false, Ok(Some(addition_source.clone())))]);
            phase!("one-addition-explicit-prepare-and-start");
            role_restore = Some((host.clone(), group.id.clone(), visitor_account.clone()));
            host.set_group_role(&group.id, &visitor_account, GroupRole::Member).await.map_err(|e| e.to_string())?;
            let (prepared, started_staging) = prepare_additions_selected(
                host_owner, &visitor, &visitor_account, &source, &host_config, true).await?;
            let additions_key = start_additions_selected(host_owner, &visitor, &visitor_account, prepared).await?;
            handler_observation = Some(pair.service(1)?.observe_upload_handlers(APP)?);
            phase!("one-addition-committed-forgotten-and-closed");
            let destination = source.join("Requester additions.bin");
            addition_timings.push(AdditionTiming::new(timing_origin, "one-new-file-success", caller_bytes.len() as u64));
            let added = add_file_selected(visitor_owner, &visitor, &additions_key,
                &visitor_config, AdditionFile { local: &addition_source, destination: &destination,
                    bytes: &caller_bytes, existing: None }, addition_timings.last_mut().ok_or("addition timing missing")?).await?;
            // The helper has checked exact committed receipt, both readbacks,
            // durable Forget and original session retirement before this binding.
            attribution_identity = Some((added.get("session").and_then(Value::as_str)
                .ok_or("verified attribution session absent")?.to_owned(),
                added.pointer("/receipt/operation").and_then(Value::as_u64)
                    .ok_or("verified attribution operation absent")?));
            handler_expected = Some((attribution_identity.as_ref().ok_or("verified session absent")?.0.clone(),
                serde_json::from_value(added.get("receipt").cloned().ok_or("verified committed receipt absent")?)
                    .map_err(|error| error.to_string())?));
            phase!("one-addition-host-stop");
            stop_selected(host_owner, &additions_key).await?;
            catalog(&visitor, &additions_key, false).await?;
            let journal = upload_journal(&host_config)?;
            check(journal.get("retired").and_then(Value::as_bool) == Some(true)
                && journal.get("consumed").and_then(Value::as_array).is_some_and(Vec::is_empty)
                && matches!(std::fs::symlink_metadata(&started_staging), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
                && std::fs::read_dir(&source).map_err(|e| e.to_string())?.count() == 2
                && std::fs::read(source.join("Owned bytes.bin")).map_err(|e| e.to_string())? == bytes,
                "one-addition Stop retained acknowledged storage or changed unrelated bytes")?;
            check(serde_json::to_value(host.list_resources().await.map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())? == legacy_before,
                "one-addition consent or Stop changed legacy resources")?;
            evidence = json!({"controller_path":true,"normal_host_pump":true,
                "single_successful_addition":added,"integrity_verified":true,
                "profile_chunk_bytes":65503,"payload_bytes":16777217,
                "host_stop_after_ordinary_forget":true,"staging_retired":true,
                "copy_conflict_or_fullflow_claim":false,"physical_lan_claim":false});
            phase!("exercise-complete");
            return Ok::<(), String>(());
        }
        phase!("explicit-registration-refresh");
        let original = owners[0].clone();
        original.select_owned_outcomes(vec![(true, Ok(None))]);
        let before = host.app_registration_binding().await.map_err(|e| e.to_string())?
            .ok_or("original registration absent")?;
        host.register_app("Temporary registration regression", before.app.protocols.clone()).await.map_err(|e| e.to_string())?;
        host.register_app(before.app.display_name.clone(), before.app.protocols.clone()).await.map_err(|e| e.to_string())?;
        let changed = host.app_registration_binding().await.map_err(|e| e.to_string())?
            .ok_or("restored registration absent")?;
        check(before.account_public_key == changed.account_public_key && before.provider_instance == changed.provider_instance
            && before.app == changed.app && before.registration_revision != changed.registration_revision,
            "real Provider must retain exact AppRecord/account/provider with a different revision")?;
        dispatch(&original, ui::Operation::ChooseFolder)?;
        observed(&original, |p| p.catalog == ui::CatalogState::Failed(ui::Issue::RegistrationChanged)
            && p.refresh_available).await;
        check(original.owned_picker_outcomes_remaining() == 1 && original.take_registration_refresh().is_none(),
            "Share must reject stale registration before picker and must not create recovery intent")?;
        dispatch(&original, ui::Operation::Refresh)?;
        let mut projection = original.snapshot();
        let expected = loop {
            if let Some(binding) = original.take_registration_refresh() { break binding; }
            projection = original.observe(projection.revision).await;
            if matches!(projection.catalog, ui::CatalogState::Failed(_)) && projection.refresh_available {
                return Err("explicit Refresh did not produce a fresh-registration handoff".into());
            }
        };
        check(expected == changed, "Refresh ticket must bind the exact current registration")?;
        registration_owner_closed(&original).await?;
        let side = pair.side(0)?;
        let context = Context { account_id: side.account_id, generation: 1, endpoint: side.endpoint,
            config_dir: root.join("host-owner") };
        // A change between the ticket and reacquisition is rejected, never registered over.
        host.register_app("Intervening registration regression", changed.app.protocols.clone()).await.map_err(|e| e.to_string())?;
        let intervening = host.app_registration_binding().await.map_err(|e| e.to_string())?;
        let rejected = Controller::attach_registered(context.clone(), pair.runtime(0)?, expected);
        owners.push(rejected.clone());
        observed(&rejected, |p| p.catalog == ui::CatalogState::Failed(ui::Issue::Changed)).await;
        check(host.app_registration_binding().await.map_err(|e| e.to_string())? == intervening,
            "read-only reacquisition must not replace a changed registration")?;
        registration_owner_closed(&rejected).await?;
        host.register_app(changed.app.display_name.clone(), changed.app.protocols.clone()).await.map_err(|e| e.to_string())?;
        let expected = host.app_registration_binding().await.map_err(|e| e.to_string())?.ok_or("restored registration absent")?;
        let recovered = Controller::attach_registered(context, pair.runtime(0)?, expected.clone());
        owners.push(recovered.clone());
        attached(&recovered, "refreshed host", |p| p.choose_available).await?;
        check(recovered.scope() != original.scope() && host.app_registration_binding().await.map_err(|e| e.to_string())? == Some(expected),
            "fresh scope must acquire the exact restored binding without registration mutation")?;
        check(recovered.dispatch(ui::Intent { scope: original.scope(), projection_revision: recovered.snapshot().revision,
            operation: ui::Operation::ChooseFolder }) == Err(ui::Issue::Changed), "old scope was renewed")?;
        dispatch(&recovered, ui::Operation::Refresh)?;
        observed(&recovered, |p| p.catalog == ui::CatalogState::Ready && p.choose_available).await;
        evidence["registration_refresh"] = json!({"equal_record_new_revision": true, "share_picker_not_entered": true,
            "explicit_refresh_ticket": true, "original_clean_join": true, "intervening_change_rejected": true,
            "fresh_scope": true, "read_only_reacquisition": true, "old_scope_rejected": true});
        let host_owner = owners.last().expect("recovered host");
        let visitor_owner = &owners[1];
        let mut host_choices = picker_rejections(true);
        host_choices.extend([(true, Ok(Some(source.clone()))),
            (true, Ok(Some(root.join("absent-selected-root")))), (true, Ok(Some(source.clone()))),
            (true, Ok(Some(source.clone()))), (true, Ok(Some(source.clone())))]);
        host_owner.select_owned_outcomes(host_choices);
        let mut copy_choices = picker_rejections(false);
        copy_choices.extend([(false, Ok(Some(destination.join("copy-one.bin")))),
            (false, Ok(Some(destination.join("copy-two.bin")))),
            (false, Ok(Some(addition_source.clone()))), (false, Ok(Some(addition_source.clone()))),
            (false, Ok(Some(interrupted_source.clone())))]);
        visitor_owner.select_owned_outcomes(copy_choices);
        phase!("intentional-folder-picker-rejections");
        rejected_folder_choices(host_owner, &host).await?;
        phase!("first-start");
        let first = start_selected(host_owner, &visitor, &visitor_account).await?;
        check(host_owner.snapshot().catalog == ui::CatalogState::Ready,
            "successful original Choose retained stale picker feedback")?;
        phase!("first-active-catalog");
        catalog(&visitor, &first, true).await?;
        phase!("intentional-copy-picker-rejections");
        rejected_copy_choices(visitor_owner, &first, &destination, &bytes).await?;
        phase!("first-real-copy");
        let first_copy = copy_selected(
            visitor_owner,
            &first,
            &destination.join("copy-one.bin"),
            &bytes,
            0,
        )
        .await?;
        phase!("actual-access-preview-apply-and-cas-recovery");
        let policy_evidence = manage_policy(host_owner, &host, &first, &visitor_account,
            &destination.join("copy-one.bin"), &bytes).await?;
        phase!("first-stop");
        stop_selected(host_owner, &first).await?;
        check(host_owner.snapshot().catalog == ui::CatalogState::Ready,
            "first Stop exposed stale picker feedback")?;
        phase!("first-stopped-catalog");
        catalog(&visitor, &first, false).await?;
        let legacy_stopped =
            serde_json::to_value(host.list_resources().await.map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        check(
            legacy_stopped == legacy_before,
            "sidecar publish/Stop mutated legacy resources",
        )?;
        phase!("intentional-absent-root-review");
        dispatch(host_owner, ui::Operation::ChooseFolder)?;
        let failed_review = observed(host_owner, |p| {
            matches!(&p.screen, ui::Screen::Review(review)
                if matches!(review.phase, ui::ExportPhase::Failed(_)) && review.cancel_available)
        })
        .await;
        let ui::Screen::Review(failed_review) = failed_review.screen else {
            return Err("failed original review absent".into());
        };
        phase!("cancel-absent-root-review");
        dispatch(
            host_owner,
            ui::Operation::CancelReview {
                review: failed_review.id,
                share: failed_review.key.clone(),
            },
        )?;
        observed(host_owner, |p| {
            matches!(p.screen, ui::Screen::Overview) && p.choose_available
        })
        .await;
        expected_failed_review = Some((owners.len() - 1, failed_review.id, failed_review.key));
        check(
            host_owner
                .snapshot()
                .own
                .iter()
                .any(|r| r.key == first && r.phase == ui::ExportPhase::Stopped),
            "failed new root selection discarded original stopped export",
        )?;
        phase!("second-start");
        let second = start_selected(host_owner, &visitor, &visitor_account).await?;
        check(host_owner.snapshot().catalog == ui::CatalogState::Ready,
            "successful reapproval retained stale picker feedback")?;
        check(
            second.export_id == first.export_id
                && second.revision > first.revision
                && second.account_id == first.account_id
                && second.device_id == first.device_id
                && second.resource == first.resource,
            "explicit reapproval changed owner or failed to advance original export epoch",
        )?;
        phase!("second-active-catalog");
        catalog(&visitor, &second, true).await?;
        phase!("second-real-copy");
        let second_copy = copy_selected(
            visitor_owner,
            &second,
            &destination.join("copy-two.bin"),
            &bytes,
            1,
        )
        .await?;
        let receipts = visitor_owner.owned_joined_receipts();
        check(
            receipts.len() == 2
                && receipts[0].identity.context.session.id
                    != receipts[1].identity.context.session.id
                && receipts[0].identity.operation != receipts[1].identity.operation
                && receipts[0].identity.descriptor.token != receipts[1].identity.descriptor.token,
            "reapproval reused original session or copy operation identity",
        )?;
        phase!("second-stop");
        stop_selected(host_owner, &second).await?;
        check(host_owner.snapshot().catalog == ui::CatalogState::Ready,
            "second Stop exposed stale picker feedback")?;
        phase!("second-stopped-catalog");
        catalog(&visitor, &second, false).await?;
        check(
            serde_json::to_value(host.list_resources().await.map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?
                == legacy_before,
            "reapproval changed legacy resource records",
        )?;
        phase!("prepare-additions-then-cancel");
        let host_config = root.join("host-owner");
        let (cancelled, cancelled_staging) = prepare_additions_selected(
            host_owner, &visitor, &visitor_account, &source, &host_config, false).await?;
        dispatch(host_owner, ui::Operation::CancelReview { review: cancelled.id, share: cancelled.key.clone() })?;
        observed(host_owner, |p| matches!(p.screen, ui::Screen::Overview) && p.choose_available).await;
        check(host_owner.snapshot().own.iter().any(|row| row.key == second
            && row.phase == ui::ExportPhase::Stopped && !row.cleanup_pending),
            "cancelled additions discarded the original stopped export")?;
        unpublished(&visitor, &cancelled.key).await?;
        additions_retired(&host_config, &source, &cancelled_staging, &bytes)?;
        phase!("prepare-additions-then-explicit-start");
        // Retain the restoration obligation before this request can become uncertain.
        role_restore = Some((host.clone(), group.id.clone(), visitor_account.clone()));
        host.set_group_role(&group.id, &visitor_account, GroupRole::Member).await.map_err(|e| e.to_string())?;
        let (prepared, started_staging) = prepare_additions_selected(
            host_owner, &visitor, &visitor_account, &source, &host_config, true).await?;
        let additions_key = start_additions_selected(host_owner, &visitor, &visitor_account, prepared).await?;
        phase!("actual-mismatched-stream-profile-rejected-before-open");
        let mismatch_operation = SessionOperationId { namespace: hex::encode(Sha256::digest([
            root.as_os_str().as_encoded_bytes(), b"/stream-profile-mismatch"].concat()))[..32].into(), sequence: 1 };
        addition = Some(OwnedAddition { client: visitor.clone(), operation: mismatch_operation, requester: None });
        let mismatched_profile = reject_mismatched_addition(addition.as_ref().ok_or("mismatch original owner absent")?,
            &additions_key).await?;
        addition = None;
        check(std::fs::read(source.join("Owned bytes.bin")).map_err(|e| e.to_string())? == bytes
            && upload_journal(&host_config)?.get("consumed").and_then(Value::as_array).is_some_and(Vec::is_empty),
            "rejected profile changed source bytes or invented a receipt")?;
        phase!("actual-requester-add-file-committed-and-closed");
        let caller_destination = source.join("Requester additions.bin");
        let visitor_config = root.join("requester-owner");
        addition_timings.push(AdditionTiming::new(timing_origin, "new-file-success", caller_bytes.len() as u64));
        let caller_added = add_file_selected(visitor_owner, &visitor, &additions_key,
            &visitor_config, AdditionFile { local: &addition_source, destination: &caller_destination,
                bytes: &caller_bytes, existing: None }, addition_timings.last_mut().ok_or("addition timing missing")?).await?;
        phase!("actual-requester-add-file-conflict-and-closed");
        let conflicting_bytes: Vec<u8> = caller_bytes.iter().map(|byte| byte ^ 0xa5).collect();
        std::fs::write(&addition_source, &conflicting_bytes).map_err(|e| e.to_string())?;
        addition_timings.push(AdditionTiming::new(timing_origin, "existing-name-conflict", conflicting_bytes.len() as u64));
        let caller_conflict = add_file_selected(visitor_owner, &visitor, &additions_key,
            &visitor_config, AdditionFile { local: &addition_source, destination: &caller_destination,
                bytes: &conflicting_bytes, existing: Some(&caller_bytes) }, addition_timings.last_mut().ok_or("addition timing missing")?).await?;
        check(caller_added.get("session") != caller_conflict.get("session")
            && caller_added.get("session_operation") != caller_conflict.get("session_operation")
            && std::fs::read(source.join("Owned bytes.bin")).map_err(|e| e.to_string())? == bytes,
            "separate explicit Add-file attempts reused session admission or changed the original host file")?;
        phase!("actual-member-upload-before-controller-stop");
        let added_bytes = b"Owned Controller receipt acknowledgement\n";
        let intent = upload::Intent { parent: centeral_sdk::live_folder::ROOT_HANDLE.into(),
            name: "Added through Controller.bin".into(), size: added_bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(added_bytes)) };
        let operation = SessionOperationId {
            namespace: hex::encode(Sha256::digest(root.as_os_str().as_encoded_bytes()))[..32].into(), sequence: 1,
        };
        save(&root.join("original-controller-upload-operation.json"),
            &json!({"operation":operation,"intent":intent,"target_account":additions_key.account_id,
                "target_device":additions_key.device_id,"export_id":additions_key.export_id,
                "export_revision":additions_key.revision,"app_id":additions_key.app_id,
                "resource":additions_key.resource,"resource_public_key":additions_key.public_key}))?;
        addition = Some(OwnedAddition { client: visitor.clone(), operation, requester: None });
        let owned = addition.as_mut().ok_or("original upload owner absent")?;
        open_addition(&pair, owned, &additions_key).await?;
        let requester = owned.requester.as_mut().ok_or("original upload requester absent")?;
        check(*requester.profile() == upload::UploadProfile::LegacyV1
            && !requester.context().session.metadata.contains_key(upload::PROFILE_METADATA),
            "default v1 caller was silently opted into the streamed profile")?;
        let begun = addition_state(requester, upload::Command::Begin { intent: intent.clone() }).await?;
        check(begun.intent == intent && begun.phase == upload::Phase::Receiving && begun.bytes == 0,
            "Begin did not retain the original new-file intent")?;
        let chunked = addition_state(requester, upload::Command::Chunk {
            operation: begun.operation, offset: 0, bytes: added_bytes.to_vec(),
        }).await?;
        check(chunked.operation == begun.operation && chunked.intent == intent && chunked.bytes == intent.size,
            "Chunk changed the original upload operation or byte count")?;
        let committed = addition_state(requester, upload::Command::Commit { operation: begun.operation }).await?;
        check(committed.operation == begun.operation && committed.intent == intent
            && committed.phase == upload::Phase::Committed && committed.bytes == intent.size
            && committed.sha256 == intent.sha256 && requester.uncertain_operation().is_none(),
            "actual upload did not commit the original complete bytes and digest")?;
        let upload_session = requester.context().session.id.clone();
        check(std::fs::read(source.join(&intent.name)).map_err(|e| e.to_string())? == added_bytes
            && std::fs::read(source.join("Owned bytes.bin")).map_err(|e| e.to_string())? == bytes,
            "actual new-file commit changed the original file or lost uploaded bytes")?;
        check(upload_journal(&host_config)?.get("consumed").and_then(Value::as_array).is_some_and(Vec::is_empty)
            && started_staging.is_dir(), "receipt was consumed or staging retired before ordinary Controller Stop")?;
        // No visitor Forget: only Controller Stop may consume and ACK this receipt.

        phase!("actual-requester-stop-during-held-begin-reply");
        let interrupted_destination = source.join("Interrupted requester.bin");
        let caller_stopped = stop_pending_addition(&pair, visitor_owner, &visitor, &additions_key,
            &visitor_config, AdditionFile { local: &interrupted_source, destination: &interrupted_destination,
                bytes: &interrupted_bytes, existing: None }).await?;
        stopped_caller_recovery = Some(visitor_config.join("shared-folders-requester/operations.json"));
        phase!("stop-additions-original-owner");
        stop_selected(host_owner, &additions_key).await?;
        catalog(&visitor, &additions_key, false).await?;
        let journal = upload_journal(&host_config)?;
        let manual_consumed = json!({"session":upload_session,"peer_account":visitor_account,"receipt":committed});
        let expected_consumed = journal.get("consumed").and_then(Value::as_array)
            .ok_or("host Stop durable receipts absent")?;
        check(journal.get("retired").and_then(Value::as_bool) == Some(true)
            && expected_consumed.len() == 2 && expected_consumed.contains(&manual_consumed),
            "Controller Stop did not durably consume the exact original session/peer receipt")?;
        let interrupted_receipt = stopped_addition_receipt(expected_consumed, &caller_stopped,
            &visitor_account, &interrupted_destination)?;
        check(matches!(std::fs::symlink_metadata(&started_staging), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            && std::fs::read_dir(&source).map_err(|e| e.to_string())?.count() == 3
            && std::fs::read(source.join(&intent.name)).map_err(|e| e.to_string())? == added_bytes
            && std::fs::read(&caller_destination).map_err(|e| e.to_string())? == caller_bytes
            && std::fs::read(source.join("Owned bytes.bin")).map_err(|e| e.to_string())? == bytes,
            "Controller ACK/retirement lost committed bytes or retained original staging")?;
        check(serde_json::to_value(host.list_resources().await.map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())? == legacy_before,
            "additions consent or Stop changed legacy resource records")?;
        phase!("exercise-complete");
        evidence = json!({"controller_path":true,"filesystem_adapter":true,"normal_host_pump":true,
            "picker_cancel_denied_no_response_both_modes":true,"failed_picker_no_effect_start":true,
            "successful_choose_cleared_only_owned_picker_feedback":true,
            "failed_picker_original_session_retired_close_jobs_joined":true,"failed_picker_back_and_retry_observed":true,
            "remote_catalog_active_observed":true,"remote_stop_catalog_absence_observed":true,
            "legacy_resource_records_unchanged":true,"failed_root_preserved_original_export":true,
            "same_export_higher_revision":true,"copies":[first_copy,second_copy],
            "initial_preview_before_each_start":true,"catalog_inactive_at_pre_start_checkpoints":true,
            "policy_editor":policy_evidence,
            "additions_prepare_cancel_unpublished_staging_retired":true,
            "additions_prepare_explicit_start_armed_stop_retired":true,
            "additions_transfer_or_receipt_ack_exercised":true,
            "controller_consumed_upload":expected_consumed,"manual_host_receipt_visitor_forget_sent":false,
            "requester_add_file":caller_added,"requester_add_file_conflict":caller_conflict,
            "requester_stop_held_begin":caller_stopped,"host_stop_cancelled_held_begin":interrupted_receipt,
            "production_caller_forget_observed":true,
            "streamed_source_bytes":caller_bytes.len(),"larger_than_v1":caller_bytes.len() as u64 > upload::MAX_FILE_BYTES,
            "legacy_profile_on_stream_approved_root":true,"mismatched_profile":mismatched_profile,
            "ordinary_stop_after_copy":true,"inflight_copy_cancellation_exercised":false,
            "physical_lan_or_throughput_claim":false});
        Ok::<(), String>(())
    }))
    .catch_unwind()
    .await;
    let exercise_end_us = timing_origin.elapsed().as_micros();
    let mut errors = match exercise {
        Ok(Ok(Ok(()))) => Vec::new(),
        Ok(Ok(Err(error))) => vec![error],
        Ok(Err(_)) => vec![format!(
            "original {exercise_seconds}s exercise deadline elapsed"
        )],
        Err(_) => vec!["exercise panicked; original owners retained for cleanup".into()],
    };
    // Only fixed enum labels/flags; no raw backend response, selected path or identity.
    let exercise_projections: Vec<Value> = owners
        .iter()
        .map(|owner| projection_summary(owner))
        .collect();
    let cleanup_start_us = timing_origin.elapsed().as_micros();
    if transfer_observation.is_some() {
        eprintln!(
            "shared_folder_fixture_diagnostic={}",
            json!({
                "schema":1,"event":"original_controller_cleanup_started","owner_count":owners.len(),
                "projection_scopes":diagnostic_controller_scopes(&owners)
            })
        );
    }
    for owner in &owners {
        owner.request_stop();
    }
    // Bounded latest actual observation for every original owner, including
    // failed or still-pending joins; null means this owner was not observed.
    let mut closures = vec![Value::Null; owners.len()];
    let cleanup = tokio::time::timeout(Duration::from_secs(60), async {
        // Attempt both obligations even if one reports failure; do not invent settlement.
        if let Some((client, group, account)) = &role_restore {
            match client.set_group_role(group, account, GroupRole::Spectator).await {
                Ok(_) => role_restored = true,
                Err(_) => errors.push("original visitor Spectator restoration failed".into()),
            }
        } else { role_restored = true; }
        if let Some(owned) = &addition {
            match owned.settle().await {
                Ok(()) => addition_settled = true,
                Err(_) => errors.push("original upload session retirement unresolved".into()),
            }
        } else { addition_settled = true; }
        let mut released = vec![false; owners.len()];
        let mut terminal_unreleased = vec![false; owners.len()];
        // Poll original retained joins in rounds so a pending or failed owner
        // does not prevent an independent owner from reporting its closure.
        while (0..owners.len()).any(|index| !released[index] && !terminal_unreleased[index]) {
            for (index, owner) in owners.iter().enumerate() {
                if released[index] || terminal_unreleased[index] { continue; }
                let closure = owner.join().await;
                let can_release = closure.can_release_current_owner();
                // At most one terminal marker per original Controller; pending
                // observations still use the unchanged receipt and timeout.
                if transfer_observation.is_some() && (can_release || !closure.errors.is_empty()) {
                    eprintln!("shared_folder_fixture_diagnostic={}", json!({
                        "schema":1,"event":"original_controller_join_observed","owner_index":index,
                        "tasks_joined":closure.tasks_joined,"local_io_joined":closure.local_io_joined,
                        "sessions_settled":closure.sessions_settled,"cleanup_pending":closure.cleanup_pending,
                        "can_release_current_owner":can_release,"error_count":closure.errors.len()
                    }));
                }
                let acknowledged_failed_review = expected_failed_review.as_ref()
                    .filter(|(expected_owner, _, _)| *expected_owner == index)
                    .is_some_and(|(_, review, share)| {
                        closure.acknowledged_review_failures.len() == 1
                            && closure.acknowledged_review_failures[0].review == *review
                            && closure.acknowledged_review_failures[0].share == *share
                    });
                if can_release && expected_failed_review.as_ref().is_some_and(|(owner, _, _)| *owner == index)
                    && !acknowledged_failed_review {
                    errors.push("original cancelled failed review history was not retained by its exact Controller".into());
                }
                if !closure.acknowledged_review_failures.is_empty() && !acknowledged_failed_review {
                    errors.push("unexpected Controller acknowledged-review history".into());
                }
                let retained_original_result = index == 1 && stopped_caller_recovery.is_some()
                    && closure.retained_recovery == stopped_caller_recovery
                    && closure.cleanup_pending && can_release
                    && stopped_caller_recovery.as_ref().is_some_and(|path| {
                        let report = format!("Historical additions recovery retained at {}", path.display());
                        closure.errors.as_slice() == std::slice::from_ref(&report)
                    });
                // Releasing settled live work never declares historical debt
                // retired or makes an unexpected recovery result a test pass.
                if !retained_original_result {
                    errors.extend(closure.errors.clone());
                    if can_release && closure.cleanup_pending && closure.errors.is_empty() {
                        errors.push(format!("Original Controller {index} retained unexpected recovery debt"));
                    }
                }
                released[index] = can_release;
                terminal_unreleased[index] = !can_release && !closure.errors.is_empty();
                closures[index] = json!({"owner_index":index,"tasks_joined":closure.tasks_joined,
                    "local_io_joined":closure.local_io_joined,"sessions_settled":closure.sessions_settled,
                    "cleanup_pending":closure.cleanup_pending,"can_release_current_owner":can_release,
                    "retained_recovery":closure.retained_recovery,"retained_original_remote_result":retained_original_result,
                    "acknowledged_failed_review":acknowledged_failed_review,
                    "acknowledged_review_diagnostics":closure.acknowledged_review_failures.iter().map(|history| &history.error).collect::<Vec<_>>(),
                    "errors":closure.errors});
            }
            tokio::task::yield_now().await;
        }
        check(released.iter().all(|released| *released),
            "original Controller live obligations unresolved; Provider pair retained")?;
        owners.clear();
        check(role_restored && addition_settled,
            "original role or upload session obligation unresolved; Provider pair retained")?;
        if transfer_observation.is_some() {
            eprintln!("shared_folder_fixture_diagnostic={}", json!({
                "schema":1,"event":"provider_pair_cleanup_started"
            }));
        }
        pair.cleanup().await
    }).await;
    let cleanup_ok = match cleanup {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            errors.push(error);
            false
        }
        Err(_) => {
            errors.push("original 60s cleanup deadline elapsed; owners retained".into());
            false
        }
    };
    let cleanup_end_us = timing_origin.elapsed().as_micros();
    let remaining = pair.owned_remaining();
    let mut chunk_attribution = if matches!(case, ControllerCase::UploadAttribution) {
        transfer_observation.as_ref().map(|collector| {
            collector.attribution(
                attribution_identity
                    .as_ref()
                    .map(|(session, operation)| (session.as_str(), *operation)),
                addition_timings
                    .first()
                    .is_some_and(|timing| timing.committed_verified),
            )
        })
    } else {
        None
    };
    if matches!(case, ControllerCase::UploadAttribution)
        && !chunk_attribution
            .as_ref()
            .is_some_and(|value| value.get("valid").and_then(Value::as_bool) == Some(true))
    {
        errors.push("one-addition timing contains missing, mismatched, failed or invalid nested observations".into());
    }
    let mut provider_handler_attribution = handler_observation.as_ref().map(|capture| {
        capture.report(
            handler_expected
                .as_ref()
                .map(|(session, receipt)| (session.as_str(), receipt)),
            chunk_attribution.as_ref(),
            addition_timings
                .first()
                .is_some_and(|timing| timing.committed_verified),
        )
    });
    if matches!(case, ControllerCase::UploadAttribution)
        && !provider_handler_attribution
            .as_ref()
            .is_some_and(|value| value.get("valid").and_then(Value::as_bool) == Some(true))
    {
        errors.push(
            "requester Handler attribution is incomplete, ambiguous, failed or unmatched".into(),
        );
    }
    let passed = errors.is_empty() && cleanup_ok && remaining.is_empty() && owners.is_empty();
    if let Some(attribution) = &mut provider_handler_attribution {
        attribution["overall_case_pass"] = json!(passed);
        attribution["cleanup_completed"] = json!(cleanup_ok);
        attribution["host_stop_and_staging_retired"] =
            json!(evidence.get("staging_retired").and_then(Value::as_bool) == Some(true));
    }
    if let Some(attribution) = &mut chunk_attribution {
        attribution["overall_case_pass"] = json!(passed);
        attribution["cleanup_completed"] = json!(cleanup_ok);
        attribution["host_stop_and_staging_retired"] =
            json!(evidence.get("staging_retired").and_then(Value::as_bool) == Some(true));
    }
    let saved = save(
        &report,
        &json!({"pass":passed,"case":case.name(),"evidence":evidence,"last_exercise_phase":last_phase,"entered_phases":entered_phases,
            "exercise_projections":exercise_projections,"controller_closures":closures,
            "timing":{"unit":"microseconds since monotonic exercise origin","phases":phase_times,
                "exercise_end_us":exercise_end_us,"cleanup_start_us":cleanup_start_us,"cleanup_end_us":cleanup_end_us,
                "additions":addition_timings.iter().map(AdditionTiming::report).collect::<Vec<_>>(),
                "worker_transfer_observations":transfer_observation.as_ref().map(transfer_observation::Collector::snapshot),
                "chunk_attribution":chunk_attribution,"provider_handler_attribution":provider_handler_attribution},
        "cleanup_completed":cleanup_ok,"visitor_spectator_restored":role_restored,
        "original_upload_operation_settled":addition_settled,
        "stopped_caller_remote_result_retained":stopped_caller_recovery,
        "unresolved_upload_operation":addition.as_ref().filter(|_| !addition_settled).map(|owned| &owned.operation),
        "uncertain_upload_command":addition.as_ref().and_then(|owned| owned.requester.as_ref()).and_then(|requester| requester.uncertain_operation()),
        "remaining_original_owners":remaining,"errors":errors,
        "exercise_seconds":exercise_seconds,"debug_assertions":cfg!(debug_assertions),"cleanup_seconds":60,"retained_fixture":root}),
    );
    if !addition_settled {
        std::mem::forget(addition);
    }
    if !role_restored {
        std::mem::forget(role_restore);
    }
    if !cleanup_ok || !owners.is_empty() {
        std::mem::forget(owners);
        std::mem::forget(pair);
    }
    assert!(
        passed && saved.is_ok(),
        "actual Shared folders fixture {}: {report:?}; receipt {saved:?}",
        root.display()
    );
}
