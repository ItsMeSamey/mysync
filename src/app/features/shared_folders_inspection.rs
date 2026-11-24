//! Explicit read-only inspection of a selected folder. Saved locators are evidence,
//! never a capability to reopen the historical owner or finish its cleanup.
use super::*;
use sha2::{Digest as _, Sha256};

#[cfg(test)]
#[path = "shared_folders_inspection_tests.rs"]
mod tests;

pub(super) struct InspectionOwner {
    id: OpaqueId,
    saved: HostUploadJournal,
    expected: HostUploadJournal,
    review: InspectionReview,
    stop: LinuxFolderStop,
    eligible: bool,
    retirement_started: bool,
    storage: Option<LinuxRetiredUploadStorage>,
    completed: Option<LinuxCompletedUploadRetirement>,
    qualification_failure: Option<ui::RecoveryInspection>,
}

enum InspectionReview {
    ReadOnly(Box<LinuxFolderReview>),
    Empty(Box<LinuxEmptyUploadRecovery>),
}
impl InspectionReview {
    fn provider_instance(&self) -> &str {
        match self {
            Self::ReadOnly(review) => review.provider_instance(),
            Self::Empty(review) => review.provider_instance(),
        }
    }
    fn projection(&self) -> std::result::Result<LinuxFolderProjection, String> {
        match self {
            Self::ReadOnly(review) => review.projection(),
            Self::Empty(review) => review.projection(),
        }
    }
}

pub(super) fn retirement_admissible(
    view: &ui::Projection,
    id: OpaqueId,
    key: &ui::ShareKey,
) -> bool {
    matches!(&view.screen, ui::Screen::Review(shown)
        if shown.id == id && shown.key == *key && shown.phase == ui::ExportPhase::Ready
            && matches!(&shown.purpose, ui::ReviewPurpose::InspectRecovery { report: Some(report) }
                if report.empty_cleanup == Some(ui::EmptyRecoveryState::Eligible)))
}

pub(super) fn admissible(view: &ui::Projection, key: &ui::ShareKey) -> bool {
    matches!(view.screen, ui::Screen::Overview)
        && view.refresh_available
        && view.own.iter().filter(|row| row.key == *key).count() == 1
        && view.own.iter().any(|row| {
            row.key == *key
                && !row.stop_available
                && row.upload_cleanup.as_ref().is_some_and(|cleanup| {
                    cleanup.retained_recovery && cleanup.recovery_locator.is_some()
                })
        })
}

fn staging_name(saved: &HostUploadJournal) -> Result<String> {
    let name = saved
        .recovery_locator
        .as_deref()
        .ok_or(ui::Issue::Unavailable)?;
    let suffix = name
        .strip_prefix(".centeral-folder-upload-")
        .ok_or(ui::Issue::Changed)?;
    if suffix.len() != 32
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ui::Issue::Changed);
    }
    Ok(name.to_owned())
}

impl Controller {
    async fn select_inspection_path(
        &self,
        id: OpaqueId,
        share: &ui::ShareKey,
    ) -> Result<Option<PathBuf>> {
        {
            let _admission = self.admission.lock().map_err(unavailable)?;
            if self.stopping.load(Ordering::Acquire) {
                return Err(ui::Issue::Cancelled);
            }
            if !matches!(&self.snapshot().screen, ui::Screen::Review(shown)
                if shown.id == id && shown.key == *share
                    && matches!(shown.purpose, ui::ReviewPurpose::InspectRecovery { .. }))
            {
                return Err(ui::Issue::Changed);
            }
            if self
                .cancelled_review
                .lock()
                .map_err(unavailable)?
                .as_ref()
                .is_some_and(|cancelled| cancelled.review == id && cancelled.share == *share)
            {
                return Err(ui::Issue::Cancelled);
            }
            self.stops.lock().map_err(unavailable)?.inspection_picker = true;
        }
        let selected = self.select_path_kind(true, "", true).await;
        // Only the ordinary chooser response retires this pending dependency.
        self.stops.lock().map_err(unavailable)?.inspection_picker = false;
        selected
    }
}

impl Actor {
    fn saved_inspection(&self, key: &ui::ShareKey) -> Result<HostUploadJournal> {
        if !self.cold_upload_recovery
            || self.review.is_some()
            || self.export.is_some()
            || self.host_stop.is_some()
        {
            return Err(ui::Issue::Unavailable);
        }
        let saved = self
            .ledger
            .as_ref()
            .and_then(|ledger| ledger.state.host_upload.as_ref())
            .filter(|saved| !saved.retired && saved.key() == *key)
            .ok_or(ui::Issue::Changed)?;
        if saved.scope.account != self.context.account_id || saved.scope.resource.app_id != APP {
            return Err(ui::Issue::Changed);
        }
        staging_name(saved)?;
        Ok(saved.clone())
    }

    async fn inspection_current(&self, id: OpaqueId, saved: &HostUploadJournal) -> Result<()> {
        self.check_context().await?;
        self.inspection_still_current(id, saved)
    }

    fn inspection_still_current(&self, id: OpaqueId, saved: &HostUploadJournal) -> Result<()> {
        if self.controller.stopping.load(Ordering::Acquire) {
            return Err(ui::Issue::Cancelled);
        }
        if !self.cold_upload_recovery
            || self
                .ledger
                .as_ref()
                .and_then(|ledger| ledger.state.host_upload.as_ref())
                != Some(saved)
        {
            return Err(ui::Issue::Changed);
        }
        if !matches!(&self.controller.snapshot().screen, ui::Screen::Review(shown)
            if shown.id == id && shown.key == saved.key()
                && matches!(shown.purpose, ui::ReviewPurpose::InspectRecovery { .. }))
        {
            return Err(ui::Issue::Changed);
        }
        if self
            .controller
            .cancelled_review
            .lock()
            .map_err(unavailable)?
            .as_ref()
            .is_some_and(|cancelled| cancelled.review == id && cancelled.share == saved.key())
        {
            return Err(ui::Issue::Cancelled);
        }
        Ok(())
    }

    fn publish_inspection(
        &self,
        id: OpaqueId,
        saved: &HostUploadJournal,
        change: impl FnOnce(&mut ui::Projection),
    ) -> Result<()> {
        let _admission = self.controller.admission.lock().map_err(unavailable)?;
        self.inspection_still_current(id, saved)?;
        self.controller.publish(change);
        Ok(())
    }

    pub(super) async fn inspect_saved_recovery(&mut self, key: ui::ShareKey) -> Result<()> {
        if self.inspection.is_some() {
            return Err(ui::Issue::Unavailable);
        }
        let saved = self.saved_inspection(&key)?;
        let locator = staging_name(&saved)?;
        let id = OpaqueId::new();
        {
            let _admission = self.controller.admission.lock().map_err(unavailable)?;
            if self.controller.stopping.load(Ordering::Acquire)
                || !matches!(self.controller.snapshot().screen, ui::Screen::Overview)
                || self.saved_inspection(&key)? != saved
            {
                return Err(ui::Issue::Changed);
            }
            self.controller.publish(|view| {
                view.screen = ui::Screen::Review(ui::Review {
                    id,
                    key: key.clone(),
                    name: "Saved recovery".into(),
                    local_path: String::new(),
                    recipients: ui::AccessSummary::Unavailable(ui::Issue::Unavailable),
                    purpose: ui::ReviewPurpose::InspectRecovery { report: None },
                    access: None,
                    additions: None,
                    phase: ui::ExportPhase::Opening,
                    start_available: false,
                    cancel_available: true,
                })
            });
        }
        // Retain this awaited ordinary chooser. Stop cannot claim it cancelled:
        // the actor remains owned until the original portal returns or is cancelled.
        let selection = self.controller.select_inspection_path(id, &key).await;
        self.inspection_current(id, &saved).await?;
        let Some(selection) = selection? else {
            self.publish_inspection(id, &saved, |view| view.screen = ui::Screen::Overview)?;
            return Ok(());
        };
        let resource = self
            .client
            .list_resources()
            .await
            .map_err(unavailable)?
            .into_iter()
            .find(|resource| {
                resource.key == saved.scope.resource
                    && resource.public_key == saved.scope.public_key
                    && resource.kind == ResourceKind::Hyperdrive
            })
            .ok_or(ui::Issue::Changed)?;
        self.inspection_current(id, &saved).await?;
        let access = self
            .client
            .resource_access(&resource.key.resource_id, &resource.public_key)
            .await
            .map_err(unavailable)?;
        self.inspection_current(id, &saved).await?;
        if !access.can_write
            || !access.grants.iter().any(|grant| {
                matches!(
                    grant,
                    centeral_sdk::protocol::ResourceAccessGrant::LocalOwner { .. }
                )
            })
        {
            return Err(ui::Issue::PermissionLost);
        }
        // This creates only a new read-only review of the explicitly selected
        // root. It never registers a resource, starts sharing, or opens a Store.
        #[cfg(test)]
        self.controller.picker_effect(1);
        let review = self
            .runtime
            .review_linux_folder(
                APP.into(),
                resource.key.clone(),
                resource.public_key.clone(),
                selection.clone(),
            )
            .await
            .map_err(unavailable)?;
        let stop = review.stop_handle();
        // Every saved format first uses the ordinary read-only report path.
        // An anchor does not replace inspection or establish empty eligibility.
        self.inspection = Some(InspectionOwner {
            id,
            saved: saved.clone(),
            expected: saved.clone(),
            review: InspectionReview::ReadOnly(Box::new(review)),
            stop: stop.clone(),
            eligible: false,
            retirement_started: false,
            storage: None,
            completed: None,
            qualification_failure: None,
        });
        self.controller
            .stops
            .lock()
            .map_err(unavailable)?
            .inspection = Some((id, key, stop));
        self.inspection_current(id, &saved).await?;
        let owner = self.inspection.as_ref().ok_or(ui::Issue::Unavailable)?;
        if owner.review.provider_instance()
            != self
                .registration
                .as_ref()
                .ok_or(ui::Issue::Unavailable)?
                .provider_instance
        {
            return Err(ui::Issue::Changed);
        }
        let projection = owner.review.projection().map_err(unavailable)?;
        if projection.context.account != self.context.account_id
            || projection.context.resource != resource.key
            || projection.context.public_key != resource.public_key
        {
            return Err(ui::Issue::Changed);
        }
        self.publish_inspection(id, &saved, |view| {
            if let ui::Screen::Review(shown) = &mut view.screen {
                shown.local_path = selection.display().to_string();
            }
        })?;
        let InspectionReview::ReadOnly(review) = &self
            .inspection
            .as_ref()
            .ok_or(ui::Issue::Unavailable)?
            .review
        else {
            return Err(ui::Issue::Changed);
        };
        let report = review
            .inspect_upload_recovery(locator)
            .await
            .map_err(unavailable)?;
        review.ready().await.map_err(unavailable)?;
        if report.automatic_resume_supported
            || report.saved_operations > upload::MAX_OPERATIONS
            || report.unresolved_operations > report.saved_operations
        {
            return Err(ui::Issue::Changed);
        }
        self.inspection_current(id, &saved).await?;
        let shown_report = ui::RecoveryInspection {
            saved_operations: report.saved_operations,
            unresolved_operations: report.unresolved_operations,
            empty_cleanup: None,
        };
        self.publish_inspection(id, &saved, |view| {
            if let ui::Screen::Review(shown) = &mut view.screen {
                shown.purpose = ui::ReviewPurpose::InspectRecovery {
                    report: Some(shown_report.clone()),
                };
                shown.phase = ui::ExportPhase::Ready;
            }
        })?;
        // Nonempty and legacy records remain ordinary inspection-only. Even an
        // empty report is not a capability: the cleanup-only wrapper below must
        // independently prove current publication, identities, locks and inventory.
        if report.saved_operations != 0
            || report.unresolved_operations != 0
            || !saved.consumed.is_empty()
        {
            return Ok(());
        }
        let Some(anchor) = saved.recovery_anchor.clone().filter(|_| {
            saved
                .local_retirement
                .as_ref()
                .is_none_or(|value| value.phase == LinuxUploadRetirementPhase::Prepared)
        }) else {
            return Ok(());
        };
        self.inspection_current(id, &saved).await?;
        let ledger = self.ledger.as_ref().ok_or(ui::Issue::Unavailable)?;
        let mut owner = self.inspection.take().ok_or(ui::Issue::Unavailable)?;
        owner.review = match owner.review {
            InspectionReview::ReadOnly(review) => InspectionReview::Empty(Box::new(
                (*review).into_empty_upload_recovery(anchor, &ledger.owner),
            )),
            InspectionReview::Empty(review) => InspectionReview::Empty(review),
        };
        // Effect-free transfer: keep the actual owner in its slot before await.
        self.inspection = Some(owner);
        let InspectionReview::Empty(review) = &mut self
            .inspection
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .review
        else {
            return Err(ui::Issue::Changed);
        };
        if let Err(error) = review.inspect().await {
            // Preserve only the already-finished read report after its actual
            // original read context and ownership are revalidated. Permission,
            // context or unknown-owner failures take the ordinary invalidation path.
            review.validate_read_current().await.map_err(unavailable)?;
            self.inspection_current(id, &saved).await?;
            self.inspection
                .as_mut()
                .ok_or(ui::Issue::Unavailable)?
                .qualification_failure = Some(shown_report);
            return Err(unavailable(error));
        }
        review.validate_current().await.map_err(unavailable)?;
        self.inspection_current(id, &saved).await?;
        self.inspection
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .eligible = true;
        self.publish_inspection(id, &saved, |view| {
            if let ui::Screen::Review(shown) = &mut view.screen {
                let mut report = shown_report;
                report.empty_cleanup = Some(ui::EmptyRecoveryState::Eligible);
                shown.purpose = ui::ReviewPurpose::InspectRecovery {
                    report: Some(report),
                };
                shown.phase = ui::ExportPhase::Ready;
            }
        })?;
        Ok(())
    }

    pub(super) fn present_operation_failure(&mut self, issue: ui::Issue) {
        // The actor consumes this one-shot observation immediately after the
        // same failed qualification. All generic failures still invalidate reads.
        let retained = self.inspection.as_mut().and_then(|owner| {
            owner
                .qualification_failure
                .take()
                .map(|report| (owner.id, owner.expected.clone(), report))
        });
        if let Some((id, saved, mut report)) = retained {
            report.empty_cleanup = None;
            if self
                .publish_inspection(id, &saved, |view| {
                    if let ui::Screen::Review(shown) = &mut view.screen {
                        shown.purpose = ui::ReviewPurpose::InspectRecovery {
                            report: Some(report),
                        };
                        shown.phase = ui::ExportPhase::Failed(issue);
                        shown.start_available = false;
                    }
                })
                .is_ok()
            {
                return;
            }
        }
        self.controller.fail(issue);
    }

    pub(super) async fn retire_empty_recovery(
        &mut self,
        id: OpaqueId,
        key: ui::ShareKey,
    ) -> Result<()> {
        let owner = self.inspection.as_ref().ok_or(ui::Issue::Changed)?;
        if owner.id != id
            || owner.saved.key() != key
            || !owner.eligible
            || owner.retirement_started
            || !matches!(owner.review, InspectionReview::Empty(_))
        {
            return Err(ui::Issue::Changed);
        }
        let expected = owner.expected.clone();
        self.inspection_current(id, &expected).await?;
        let InspectionReview::Empty(review) = &self
            .inspection
            .as_ref()
            .ok_or(ui::Issue::Unavailable)?
            .review
        else {
            return Err(ui::Issue::Changed);
        };
        review.validate_current().await.map_err(unavailable)?;
        let anchor = expected.recovery_anchor.clone().ok_or(ui::Issue::Changed)?;
        let retirement = review
            .pending_retirement()
            .unwrap_or(LinuxUploadRetirement {
                version: 1,
                operation: fresh_id(),
                anchor,
                phase: LinuxUploadRetirementPhase::Prepared,
            });
        self.inspection_current(id, &expected).await?;
        let prepared = {
            let _admission = self.controller.admission.lock().map_err(unavailable)?;
            self.inspection_still_current(id, &expected)?;
            let owner = self.inspection.as_mut().ok_or(ui::Issue::Unavailable)?;
            owner.eligible = false;
            owner.retirement_started = true;
            let ledger = self.ledger.as_mut().ok_or(ui::Issue::Unavailable)?;
            // Persist Prepared before the cleanup-only owner may remove anything.
            ledger
                .prepare_empty_retirement(&expected, &retirement)
                .map_err(unavailable)?
        };
        let expected = self
            .ledger
            .as_ref()
            .and_then(|ledger| ledger.state.host_upload.clone())
            .ok_or(ui::Issue::Unavailable)?;
        self.inspection
            .as_mut()
            .ok_or(ui::Issue::Unavailable)?
            .expected = expected.clone();
        self.inspection_current(id, &expected).await?;
        let owner = self.inspection.as_mut().ok_or(ui::Issue::Unavailable)?;
        let InspectionReview::Empty(review) = &mut owner.review else {
            return Err(ui::Issue::Changed);
        };
        let outcome = review.retire(prepared).await;
        match outcome {
            Ok(storage) => owner.storage = Some(storage),
            Err(error) => {
                // A joined job may have produced its actual storage receipt even
                // when a later observation failed. Retain it; never infer absence.
                owner.storage = review.take_retired_storage().map_err(unavailable)?;
                return Err(unavailable(error));
            }
        }
        self.inspection_current(id, &expected).await?;
        let InspectionReview::Empty(review) = &self
            .inspection
            .as_ref()
            .ok_or(ui::Issue::Unavailable)?
            .review
        else {
            return Err(ui::Issue::Changed);
        };
        review.validate_current().await.map_err(unavailable)?;
        self.inspection_current(id, &expected).await?;
        {
            let _admission = self.controller.admission.lock().map_err(unavailable)?;
            self.inspection_still_current(id, &expected)?;
            let owner = self.inspection.as_mut().ok_or(ui::Issue::Unavailable)?;
            let storage = owner.storage.as_mut().ok_or(ui::Issue::Unavailable)?;
            let ledger = self.ledger.as_mut().ok_or(ui::Issue::Unavailable)?;
            // Only the actual root-synced Storage proof can write Completed.
            // Failure retains the original proof and keeps cold recovery true.
            owner.completed = Some(
                ledger
                    .complete_empty_retirement(&expected, storage)
                    .map_err(unavailable)?,
            );
            owner.expected = ledger
                .state
                .host_upload
                .clone()
                .ok_or(ui::Issue::Unavailable)?;
        }
        let expected = self
            .inspection
            .as_ref()
            .ok_or(ui::Issue::Unavailable)?
            .expected
            .clone();
        self.inspection_current(id, &expected).await?;
        let InspectionReview::Empty(review) = &self
            .inspection
            .as_ref()
            .ok_or(ui::Issue::Unavailable)?
            .review
        else {
            return Err(ui::Issue::Changed);
        };
        review.validate_current().await.map_err(unavailable)?;
        self.inspection_current(id, &expected).await?;
        let _admission = self.controller.admission.lock().map_err(unavailable)?;
        self.inspection_still_current(id, &expected)?;
        let completed = self
            .inspection
            .as_ref()
            .and_then(|owner| owner.completed.as_ref())
            .ok_or(ui::Issue::Unavailable)?;
        if expected.local_retirement.as_ref() != Some(completed.retirement()) || !expected.retired {
            return Err(ui::Issue::Changed);
        }
        self.cold_upload_recovery = false;
        self.controller.publish(|view| {
            view.own.retain(|row| row.key != key);
            if let ui::Screen::Review(shown) = &mut view.screen {
                shown.purpose = ui::ReviewPurpose::InspectRecovery {
                    report: Some(ui::RecoveryInspection {
                        saved_operations: 0,
                        unresolved_operations: 0,
                        empty_cleanup: Some(ui::EmptyRecoveryState::Completed),
                    }),
                };
                shown.phase = ui::ExportPhase::Ready;
            }
        });
        Ok(())
    }

    pub(super) async fn close_inspection(
        &mut self,
        shown: Option<(OpaqueId, &ui::ShareKey)>,
    ) -> Result<()> {
        if let Some(owner) = &self.inspection {
            if shown.is_some_and(|(id, key)| id != owner.id || *key != owner.saved.key()) {
                return Err(ui::Issue::Changed);
            }
            owner.stop.request_stop();
            let closure = match &owner.review {
                InspectionReview::ReadOnly(_) => owner.stop.stop_and_join().await,
                InspectionReview::Empty(review) => {
                    let closure = review.close().await;
                    if let Some(retirement) = &closure.retained_retirement {
                        // This evidence describes attempted work, not completion.
                        // The durable transaction remains owned by the account
                        // ledger after this NEW owner has normally joined.
                        if self
                            .ledger
                            .as_ref()
                            .and_then(|ledger| ledger.state.host_upload.as_ref())
                            .and_then(|saved| saved.local_retirement.as_ref())
                            .is_none_or(|saved| {
                                saved.operation != retirement.operation
                                    || saved.anchor != retirement.anchor
                            })
                        {
                            self.errors
                                .push("Saved empty recovery transaction remains unresolved".into());
                        }
                    }
                    closure.owner
                }
            };
            if !closure.can_release_current_owner() {
                return Err(ui::Issue::Unavailable);
            }
            let owner = self.inspection.as_mut().ok_or(ui::Issue::Unavailable)?;
            match &mut owner.review {
                InspectionReview::ReadOnly(_) => {
                    let cleanup = owner.stop.upload_cleanup().map_err(unavailable)?;
                    if cleanup.storage_entered || !cleanup.receipts.is_empty() {
                        return Err(ui::Issue::Changed);
                    }
                }
                InspectionReview::Empty(review) => {
                    if owner.storage.is_none() {
                        owner.storage = review.take_retired_storage().map_err(unavailable)?;
                    }
                    // Actual new-owner joins permit ordinary Close. A retained
                    // Prepared transaction remains unresolved; never call
                    // finish_upload or clear historical debt from this closure.
                    // Ordinary Close intentionally releases this joined NEW
                    // owner; its exact durable Prepared/Unresolved record is the
                    // retained disposition if final completion was not sealed.
                }
            }
            tracing::debug!(
                joined_inspection_diagnostics = closure.errors.len(),
                "Recovery inspection owner closed"
            );
            self.inspection = None;
            self.controller
                .stops
                .lock()
                .map_err(unavailable)?
                .inspection = None;
        }
        if shown.is_some() {
            self.controller
                .publish(|view| view.screen = ui::Screen::Overview);
        }
        Ok(())
    }
}

impl Ledger {
    pub(super) fn encoded_sha256(&self) -> std::result::Result<String, String> {
        let bytes = serde_json::to_vec(&self.state).map_err(|_| "Invalid requester operation")?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }
    fn prepare_empty_retirement(
        &mut self,
        expected: &HostUploadJournal,
        retirement: &LinuxUploadRetirement,
    ) -> std::result::Result<LinuxPreparedUploadRetirement, String> {
        if self.state.host_upload.as_ref() != Some(expected)
            || expected.retired
            || !expected.consumed.is_empty()
            || expected.recovery_anchor.as_ref() != Some(&retirement.anchor)
            || retirement.phase != LinuxUploadRetirementPhase::Prepared
            || expected
                .local_retirement
                .as_ref()
                .is_some_and(|old| old != retirement)
        {
            return Err("Original empty recovery record changed".into());
        }
        let mut saved = expected.clone();
        saved.local_retirement = Some(retirement.clone());
        saved.validate(&self.state.account)?;
        self.update_upload(saved)?;
        self.owner
            .prepare_retirement(retirement, &self.encoded_sha256()?)
    }
    fn complete_empty_retirement(
        &mut self,
        expected: &HostUploadJournal,
        storage: &mut LinuxRetiredUploadStorage,
    ) -> std::result::Result<LinuxCompletedUploadRetirement, String> {
        if self.state.host_upload.as_ref() != Some(expected)
            || expected.retired
            || expected.local_retirement.as_ref() != Some(storage.retirement())
        {
            return Err("Original empty recovery completion changed".into());
        }
        let mut saved = expected.clone();
        let mut completed = storage.retirement().clone();
        completed.phase = LinuxUploadRetirementPhase::CompletedLocal;
        saved.local_retirement = Some(completed);
        saved.retired = true;
        saved.validate(&self.state.account)?;
        self.update_upload(saved)?;
        self.owner
            .complete_retirement(storage, &self.encoded_sha256()?)
    }
}
