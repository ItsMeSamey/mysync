//! Presentation only for a controller-owned Shared folders workspace.
//!
//! A projection is not an approval or an IO capability. The caller must retain the
//! original review/export/session/copy owners and revalidate every emitted Intent.
//! The main-app bridge binds this view to an original retained controller.

#[path = "shared_folders_view.rs"]
mod presentation;
pub(crate) use presentation::view;

#[path = "shared_folders_model.rs"]
mod model;
pub(crate) use model::*;

use crate::app::keyboard;
use centeral_sdk::live_folder_policy::{FolderGrant, FolderPolicy, FolderPrincipal, FolderRights};
use iced::Task;
use iced::advanced::widget::Id;
use iced_winit::accessibility::OpaqueId;
use std::sync::Mutex;

impl OwnShare {
    fn cleanup_pending(&self) -> bool {
        self.cleanup_pending
            || self.upload_cleanup.as_ref().is_some_and(|cleanup| {
                cleanup.cleanup_pending
                    || cleanup.retained_receipts > 0
                    || cleanup.storage_entered && !cleanup.staging_retired
            })
            || matches!(self.phase, ExportPhase::Stopping | ExportPhase::Stopped)
                && !(self.io_joined && (self.provider_outputs_settled || self.notification_pending))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Control {
    Choose,
    Refresh,
    Details(ShareKey),
    InspectRecovery(ShareKey),
    RetireEmptyRecovery(OpaqueId),
    Browse(ShareKey),
    CheckAdditions(ShareKey),
    ChooseUpload(OpaqueId),
    AddFile(OpaqueId, OpaqueId),
    GetUpload(OpaqueId),
    CancelUpload(OpaqueId),
    CloseUpload(OpaqueId),
    UploadDetails(OpaqueId, ShareKey),
    AdditionRecoveryDetails(AdditionRecovery),
    Stop(ShareKey),
    CancelStop(ShareKey),
    ConfirmStop(ShareKey),
    Start(OpaqueId),
    CancelReview(OpaqueId),
    ReviewDetails(OpaqueId, ShareKey),
    ManageAccess(ShareKey),
    ChangeAccess(OpaqueId),
    AccessEnabled(OpaqueId),
    AccessPrincipal(OpaqueId, FolderPrincipal),
    PreviewAccess(OpaqueId),
    CancelAccessEdit(OpaqueId),
    ApplyAccess(OpaqueId, OpaqueId),
    ReloadAccess(OpaqueId),
    ChangeAdditions(OpaqueId),
    AdditionsReadEnabled(OpaqueId),
    AdditionsConsent(OpaqueId),
    AdditionsReadPrincipal(OpaqueId, FolderPrincipal),
    AdditionsPrincipal(OpaqueId, FolderPrincipal),
    CancelAdditionsEdit(OpaqueId),
    PrepareAdditions(OpaqueId),
    StartAdditions(OpaqueId, OpaqueId),
    Back(OpaqueId),
    Parent(OpaqueId),
    RefreshListing(OpaqueId),
    Entry(OpaqueId, String),
    More(OpaqueId, String),
    CancelCopy(OpaqueId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SemanticTarget {
    scope: Scope,
    revision: OpaqueId,
    control: Control,
}

#[derive(Clone, Debug)]
pub(crate) enum Message {
    Activate(SemanticTarget),
}

#[derive(Clone)]
struct AdditionsDraft {
    policy: FolderPolicy,
    /// An existing requested write bit never substitutes for this local consent.
    consent: bool,
}

pub(crate) struct State {
    projection: Projection,
    semantic_revision: OpaqueId,
    expanded: Vec<ShareKey>,
    expanded_review: Option<(OpaqueId, ShareKey)>,
    expanded_upload: Option<(OpaqueId, ShareKey)>,
    expanded_addition_recovery: Vec<AdditionRecovery>,
    cancelled_upload: Option<(OpaqueId, ShareKey)>,
    access_draft: Option<(OpaqueId, ShareKey, FolderPolicy)>,
    additions_draft: Option<(OpaqueId, ShareKey, u64, AdditionsDraft)>,
    invalidated_additions: Option<ShareKey>,
    pending_additions: Option<(OpaqueId, ShareKey)>,
    stop_review: Option<ShareKey>,
    pending: bool,
    return_focus: Option<Control>,
    ids: Mutex<Vec<(Control, Id, Id)>>,
    root_id: Id,
    status_id: Id,
    scroll_id: Id,
}

impl State {
    pub fn new(projection: Projection) -> Self {
        let mut state = Self {
            projection,
            semantic_revision: OpaqueId::new(),
            expanded: Vec::new(),
            expanded_review: None,
            expanded_upload: None,
            expanded_addition_recovery: Vec::new(),
            cancelled_upload: None,
            access_draft: None,
            additions_draft: None,
            invalidated_additions: None,
            pending_additions: None,
            stop_review: None,
            pending: false,
            return_focus: None,
            ids: Mutex::new(Vec::new()),
            root_id: Id::unique(),
            status_id: Id::unique(),
            scroll_id: Id::unique(),
        };
        state.collect_ids();
        state
    }

    pub fn projection(&self) -> &Projection {
        &self.projection
    }

    pub fn semantic_revision(&self) -> OpaqueId {
        self.semantic_revision
    }

    #[cfg(test)]
    pub fn body_id(&self) -> Id {
        self.scroll_id.clone()
    }

    /// Decision screens trap Tab; an ordinary browser can return to the Files tabs.
    pub fn keyboard_focus_scope(&self) -> Option<Id> {
        (self.stop_review.is_some()
            || matches!(
                self.projection.screen,
                Screen::Review(_) | Screen::AddFile(_)
            ))
        .then(|| self.root_id.clone())
    }

    pub fn page(&self, down: bool) -> Task<Message> {
        keyboard::scroll_page(self.scroll_id.clone(), down)
    }

    pub fn dismiss(&self) -> Option<Message> {
        let control = if let Some(key) = &self.stop_review {
            Control::CancelStop(key.clone())
        } else {
            match &self.projection.screen {
                Screen::Review(review)
                    if self.additions_draft(review).is_some()
                        && self.eligible(&Control::CancelAdditionsEdit(review.id)) =>
                {
                    Control::CancelAdditionsEdit(review.id)
                }
                Screen::Review(review)
                    if self.access_draft(review).is_some()
                        && self.eligible(&Control::CancelAccessEdit(review.id)) =>
                {
                    Control::CancelAccessEdit(review.id)
                }
                Screen::Review(review) => Control::CancelReview(review.id),
                Screen::Browse(listing) => Control::Back(listing.id),
                Screen::AddFile(upload) => {
                    if self.eligible(&Control::CancelUpload(upload.id)) {
                        Control::CancelUpload(upload.id)
                    } else {
                        Control::CloseUpload(upload.id)
                    }
                }
                Screen::Overview => return None,
            }
        };
        self.target(&control).map(Message::Activate)
    }

    /// Called for an observation from the original controller only. Rebinding to
    /// a different controller/account creates a fresh State and retires its owner.
    pub fn observe(&mut self, projection: Projection) -> Task<Message> {
        if projection.scope != self.projection.scope
            || projection.revision <= self.projection.revision
        {
            return Task::none();
        }
        let old_route = match &self.projection.screen {
            Screen::Overview | Screen::AddFile(_) => None,
            Screen::Review(review) => Some((true, review.id, String::new())),
            Screen::Browse(listing) => Some((false, listing.id, listing.directory_handle.clone())),
        };
        let old_review = match &self.projection.screen {
            Screen::Review(review) => Some((review.id, review.key.clone())),
            _ => None,
        };
        let old_upload = match &self.projection.screen {
            Screen::AddFile(upload) => Some((upload.id, upload.key.clone())),
            _ => None,
        };
        let was_additions_editing = self.additions_draft.is_some();
        self.projection = projection;
        self.semantic_revision = OpaqueId::new();
        self.pending = false;
        if !matches!(&self.projection.screen, Screen::AddFile(upload)
            if self.expanded_upload.as_ref() == Some(&(upload.id, upload.key.clone())))
        {
            self.expanded_upload = None;
        }
        if !matches!(&self.projection.screen, Screen::AddFile(upload)
            if self.cancelled_upload.as_ref() == Some(&(upload.id, upload.key.clone())))
        {
            self.cancelled_upload = None;
        }
        self.expanded_addition_recovery
            .retain(|row| self.projection.addition_recovery.contains(row));
        if self.additions_draft.as_ref().is_some_and(|(id, key, revision, _)| {
            !matches!(&self.projection.screen, Screen::Review(review) if review.id == *id && review.key == *key
                && matches!(review.additions, Some(AdditionsPreparation::Available { policy_revision, .. }) if policy_revision == *revision))
        }) { self.additions_draft = None; }
        if !matches!(&self.projection.screen, Screen::Review(review)
            if self.invalidated_additions.as_ref() == Some(&review.key))
        {
            self.invalidated_additions = None;
        }
        if !matches!(&self.projection.screen, Screen::Review(review)
            if self.pending_additions.as_ref().is_some_and(|(id, key)| *id == review.id && *key == review.key)
                && matches!(review.additions, Some(AdditionsPreparation::Preparing { .. })))
        {
            self.pending_additions = None;
        }
        if self.access_draft.as_ref().is_some_and(|(id, key, _)| {
            !matches!(&self.projection.screen, Screen::Review(review)
                if review.id == *id && review.key == *key && review.access.is_some())
        }) {
            self.access_draft = None;
        }
        if let Screen::Review(review) = &self.projection.screen
            && old_review
                .as_ref()
                .is_none_or(|(id, key)| *id != review.id || key != &review.key)
            && matches!(
                review.purpose,
                ReviewPurpose::ManageAccess {
                    preview: None,
                    recovery: false,
                    ..
                }
            )
            && let Some(access) = &review.access
        {
            self.access_draft = Some((review.id, review.key.clone(), access.policy.clone()));
        }
        self.expanded.retain(|key| {
            self.projection.own.iter().any(|row| row.key == *key)
                || self.projection.available.iter().any(|row| row.key == *key)
        });
        if self.expanded_review.as_ref().is_some_and(|(id, key)| {
            !matches!(&self.projection.screen, Screen::Review(review)
                if review.id == *id && review.key == *key)
        }) {
            self.expanded_review = None;
        }
        if self
            .stop_review
            .as_ref()
            .is_some_and(|key| !self.projection.own.iter().any(|row| row.key == *key))
        {
            self.stop_review = None;
        }
        self.collect_ids();
        if matches!(self.projection.screen, Screen::Overview)
            && let Some(origin) = self.return_focus.take()
            && let Some(control) = [origin, Control::Refresh, Control::Choose]
                .into_iter()
                .find(|control| self.eligible(control))
        {
            return keyboard::focus_if_present(self.id(&control));
        }
        let entry = match &self.projection.screen {
            Screen::AddFile(upload)
                if old_upload.as_ref() != Some(&(upload.id, upload.key.clone())) =>
            {
                [
                    Control::CancelUpload(upload.id),
                    Control::CloseUpload(upload.id),
                    Control::ChooseUpload(upload.id),
                ]
                .into_iter()
                .find(|control| self.eligible(control))
            }
            Screen::Review(review) if was_additions_editing && self.additions_draft.is_none() => {
                Some(Control::CancelReview(review.id))
            }
            Screen::Review(review)
                if old_review
                    .as_ref()
                    .is_none_or(|(id, key)| *id != review.id || key != &review.key) =>
            {
                Some(if self.access_draft(review).is_some() {
                    Control::AccessEnabled(review.id)
                } else {
                    Control::CancelReview(review.id)
                })
            }
            Screen::Browse(listing)
                if old_route != Some((false, listing.id, listing.directory_handle.clone())) =>
            {
                if matches!(old_route.as_ref(), Some((false, _, _)))
                    && self.eligible(&Control::Parent(listing.id))
                {
                    Some(Control::Parent(listing.id))
                } else if self.eligible(&Control::Back(listing.id)) {
                    Some(Control::Back(listing.id))
                } else {
                    listing
                        .copy
                        .as_ref()
                        .map(|copy| Control::CancelCopy(copy.id))
                }
            }
            _ => None,
        };
        if let Some(control) = entry.filter(|control| self.eligible(control)) {
            // A new folder must not inherit the previous directory's offset.
            // Reveal the selected control afterward so long content cannot hide it.
            return iced::advanced::widget::operate(
                iced::advanced::widget::operation::scrollable::scroll_to(
                    self.scroll_id.clone(),
                    iced::widget::scrollable::AbsoluteOffset {
                        x: Some(0.0),
                        y: Some(0.0),
                    },
                ),
            )
            .chain(keyboard::focus_if_present(self.id(&control)));
        }
        Task::none()
    }

    pub fn target(&self, control: &Control) -> Option<SemanticTarget> {
        self.eligible(control).then(|| SemanticTarget {
            scope: self.projection.scope.clone(),
            revision: self.semantic_revision,
            control: control.clone(),
        })
    }

    pub fn resolve(&self, target: SemanticTarget) -> Option<Message> {
        (target.scope == self.projection.scope
            && target.revision == self.semantic_revision
            && self.eligible(&target.control))
        .then_some(Message::Activate(target))
    }

    pub fn id(&self, control: &Control) -> Id {
        self.control_ids(control).0
    }

    fn semantic_id(&self, control: &Control) -> Id {
        self.control_ids(control).1
    }

    fn control_ids(&self, control: &Control) -> (Id, Id) {
        // Intern the exact control, including locally revealed controls. Both
        // keyboard and semantic lookups reuse its pair. Identity allocation
        // confers no authority: target/resolve still require current eligibility.
        // The registry contains only presentation IDs, never grants or owners.
        // Recover its original pairs on poison; eligibility remains separate.
        // No callbacks run under the lock. collect_ids prunes each projection.
        let mut ids = match self.ids.lock() {
            Ok(ids) => ids,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some((_, keyboard, semantic)) = ids.iter().find(|(key, _, _)| key == control) {
            (keyboard.clone(), semantic.clone())
        } else {
            let pair = (Id::unique(), Id::unique());
            ids.push((control.clone(), pair.0.clone(), pair.1.clone()));
            pair
        }
    }

    pub fn expanded(&self, key: &ShareKey) -> bool {
        self.expanded.contains(key)
    }

    pub fn review_expanded(&self, id: OpaqueId, key: &ShareKey) -> bool {
        self.expanded_review
            .as_ref()
            .is_some_and(|(current_id, current_key)| *current_id == id && current_key == key)
    }

    pub fn upload_expanded(&self, id: OpaqueId, key: &ShareKey) -> bool {
        self.expanded_upload
            .as_ref()
            .is_some_and(|(current, share)| *current == id && share == key)
    }

    fn addition_recovery_expanded(&self, row: &AdditionRecovery) -> bool {
        self.expanded_addition_recovery.contains(row)
    }

    fn upload_cancelled(&self, upload: &AddFile) -> bool {
        self.cancelled_upload
            .as_ref()
            .is_some_and(|(id, key)| *id == upload.id && *key == upload.key)
    }

    fn upload_cancel_waiting(&self, upload: &AddFile) -> bool {
        self.upload_cancelled(upload)
            && matches!(
                upload.phase,
                AddFilePhase::Checking
                    | AddFilePhase::Choosing
                    | AddFilePhase::Capturing
                    | AddFilePhase::Ready
                    | AddFilePhase::Sending { .. }
                    | AddFilePhase::Verifying
                    | AddFilePhase::Cancelling
            )
    }

    pub fn access_draft(&self, review: &Review) -> Option<&FolderPolicy> {
        self.access_draft
            .as_ref()
            .filter(|(id, key, _)| *id == review.id && key == &review.key)
            .map(|(_, _, policy)| policy)
    }

    fn additions_draft(&self, review: &Review) -> Option<&AdditionsDraft> {
        self.additions_draft
            .as_ref()
            .filter(|(id, key, _, _)| *id == review.id && *key == review.key)
            .map(|(_, _, _, draft)| draft)
    }

    fn additions_invalidated(&self, review: &Review) -> bool {
        self.invalidated_additions.as_ref() == Some(&review.key)
    }

    fn additions_editable(&self, review: &Review) -> bool {
        matches!(review.purpose, ReviewPurpose::StartSharing)
            && !self.additions_invalidated(review)
            && matches!(review.phase, ExportPhase::Ready)
            && review.access.is_some()
            && matches!(
                review.additions,
                Some(AdditionsPreparation::Available {
                    prepare_available: true,
                    ..
                })
            )
    }

    fn unique_share(&self, key: &ShareKey) -> bool {
        self.projection
            .own
            .iter()
            .filter(|row| row.key == *key)
            .count()
            + self
                .projection
                .available
                .iter()
                .filter(|row| row.key == *key)
                .count()
            == 1
    }

    fn eligible(&self, control: &Control) -> bool {
        // The original upload can be cancelled while its admitted work is pending.
        // A later observation cannot re-arm a locally admitted cancellation.
        if self.pending && matches!(self.projection.screen, Screen::AddFile(_)) {
            return matches!(control, Control::CancelUpload(_))
                && self.eligible_in_projection(control);
        }
        let preparation_cancel = matches!((&self.projection.screen, control),
            (Screen::Review(review), Control::CancelReview(id))
                if *id == review.id && self.pending_additions.as_ref()
                    .is_some_and(|(pending_id, key)| *pending_id == review.id && *key == review.key));
        if self.pending_additions.is_some() {
            return preparation_cancel && self.eligible_in_projection(control);
        }
        !self.pending && self.eligible_in_projection(control)
    }

    fn eligible_in_projection(&self, control: &Control) -> bool {
        if let Some(key) = &self.stop_review {
            return match control {
                Control::Details(expected) => {
                    expected == key
                        && self.unique_share(key)
                        && self.projection.own.iter().any(|row| row.key == *key)
                }
                Control::CancelStop(expected) => expected == key,
                Control::ConfirmStop(expected) => {
                    expected == key
                        && self.unique_share(key)
                        && self
                            .projection
                            .own
                            .iter()
                            .any(|row| row.key == *key && row.stop_available)
                }
                _ => false,
            };
        }
        if let Screen::Review(review) = &self.projection.screen
            && let Some(draft) = self.additions_draft(review)
        {
            let editable = self.additions_editable(review);
            return match control {
                Control::CancelReview(id) => *id == review.id && review.cancel_available,
                Control::CancelAdditionsEdit(id) => *id == review.id && review.cancel_available,
                Control::AdditionsReadEnabled(id) => *id == review.id && editable,
                Control::AdditionsConsent(id) => {
                    *id == review.id && editable && draft.policy.ceiling.read
                }
                Control::PrepareAdditions(id) => {
                    *id == review.id
                        && editable
                        && draft.consent
                        && draft.policy.ceiling.read
                        && draft.policy.ceiling.write
                        && draft.policy.validate().is_ok()
                }
                Control::AdditionsReadPrincipal(id, principal) => {
                    *id == review.id
                        && editable
                        && review.access.as_ref().is_some_and(|choices| {
                            choices.options.iter().any(|option| {
                                option.principal == *principal
                                    && (option.add_available
                                        || draft
                                            .policy
                                            .grants
                                            .iter()
                                            .any(|grant| grant.principal == *principal))
                            })
                        })
                }
                Control::AdditionsPrincipal(id, principal) => {
                    *id == review.id
                        && editable
                        && draft
                            .policy
                            .grants
                            .iter()
                            .any(|grant| grant.principal == *principal && grant.rights.read)
                        && review.access.as_ref().is_some_and(|choices| {
                            choices.options.iter().any(|option| {
                                option.principal == *principal
                                    && (option.add_available
                                        || draft.policy.grants.iter().any(|grant| {
                                            grant.principal == *principal && grant.rights.write
                                        }))
                            })
                        })
                }
                _ => false,
            };
        }
        if let Screen::Review(review) = &self.projection.screen
            && let Some(draft) = self.access_draft(review)
        {
            let editable = review
                .access
                .as_ref()
                .is_some_and(|access| access.preview_available);
            return match control {
                Control::CancelReview(id) => *id == review.id && review.cancel_available,
                Control::CancelAccessEdit(id) => {
                    *id == review.id
                        && review.cancel_available
                        && !matches!(
                            review.purpose,
                            ReviewPurpose::ManageAccess { preview: None, .. }
                        )
                }
                Control::AccessEnabled(id) => *id == review.id && editable,
                Control::PreviewAccess(id) => {
                    *id == review.id && editable && draft.validate().is_ok()
                }
                Control::AccessPrincipal(id, principal) => {
                    *id == review.id
                        && editable
                        && review.access.as_ref().is_some_and(|access| {
                            access.options.iter().any(|option| {
                                option.principal == *principal
                                    && (option.add_available
                                        || draft
                                            .grants
                                            .iter()
                                            .any(|grant| grant.principal == *principal))
                            })
                        })
                }
                _ => false,
            };
        }
        match (&self.projection.screen, control) {
            (Screen::Overview, Control::Choose) => self.projection.choose_available,
            (Screen::Overview, Control::Refresh) => self.projection.refresh_available,
            (Screen::Overview, Control::Details(key)) => self.unique_share(key),
            (Screen::Overview, Control::InspectRecovery(key)) => {
                self.unique_share(key)
                    && self.projection.refresh_available
                    && self.projection.own.iter().any(|row| {
                        row.key == *key
                            && !row.stop_available
                            && row.upload_cleanup.as_ref().is_some_and(|cleanup| {
                                cleanup.retained_recovery && cleanup.recovery_locator.is_some()
                            })
                    })
            }
            (Screen::Overview, Control::AdditionRecoveryDetails(row)) => {
                self.projection
                    .addition_recovery
                    .iter()
                    .filter(|current| *current == row)
                    .count()
                    == 1
            }
            (Screen::Overview, Control::CheckAdditions(key)) => {
                self.unique_share(key)
                    && !self
                        .projection
                        .addition_recovery
                        .iter()
                        .any(|row| row.key == *key)
                    && self
                        .projection
                        .available
                        .iter()
                        .any(|row| row.key == *key && row.browse_available)
            }
            (Screen::Overview, Control::Browse(key)) => {
                self.unique_share(key)
                    && self
                        .projection
                        .available
                        .iter()
                        .any(|row| row.key == *key && row.browse_available)
            }
            (Screen::Overview, Control::Stop(key)) => {
                self.unique_share(key)
                    && self
                        .projection
                        .own
                        .iter()
                        .any(|row| row.key == *key && row.stop_available)
            }
            (Screen::Overview, Control::ManageAccess(key)) => {
                self.unique_share(key)
                    && self
                        .projection
                        .own
                        .iter()
                        .any(|row| row.key == *key && row.manage_access_available)
            }
            (Screen::Review(review), Control::RetireEmptyRecovery(id)) => {
                *id == review.id
                    && matches!(review.phase, ExportPhase::Ready)
                    && matches!(&review.purpose, ReviewPurpose::InspectRecovery { report: Some(report) }
                    if report.empty_cleanup == Some(EmptyRecoveryState::Eligible))
            }
            (Screen::Review(review), Control::Start(id)) => {
                review.id == *id
                    && matches!(review.purpose, ReviewPurpose::StartSharing)
                    && review.start_available
                    && !self.additions_invalidated(review)
                    && (review.additions.is_none()
                        || matches!(
                            review.additions,
                            Some(AdditionsPreparation::Available { .. })
                        ))
                    && matches!(review.phase, ExportPhase::Ready)
            }
            (Screen::Review(review), Control::ChangeAdditions(id)) => {
                *id == review.id && self.additions_editable(review)
            }
            (Screen::Review(review), Control::StartAdditions(id, token)) => {
                *id == review.id
                    && matches!(review.purpose, ReviewPurpose::StartSharing)
                    && !self.additions_invalidated(review)
                    && matches!(review.phase, ExportPhase::Ready)
                    && matches!(&review.additions, Some(AdditionsPreparation::Prepared {
                    confirmation, policy, audience, start_available: true }) if confirmation == token
                        && audience.current && audience.prospective && !audience.armed && audience.new_file_only
                        && audience.policy.policy.as_ref() == Some(policy))
            }
            (Screen::Review(review), Control::CancelReview(id)) => {
                review.id == *id && review.cancel_available
            }
            (Screen::Review(review), Control::ReviewDetails(id, key)) => {
                review.id == *id && review.key == *key
            }
            (Screen::Review(review), Control::ChangeAccess(id)) => {
                review.id == *id
                    && !matches!(
                        review.purpose,
                        ReviewPurpose::ManageAccess { recovery: true, .. }
                    )
                    && review
                        .access
                        .as_ref()
                        .is_some_and(|access| access.preview_available)
            }
            (Screen::Review(review), Control::ApplyAccess(id, preview)) => {
                review.id == *id
                    && matches!(review.purpose, ReviewPurpose::ManageAccess { preview: Some(current),
                    recovery: false, apply_available: true, .. } if current == *preview)
            }
            (Screen::Review(review), Control::ReloadAccess(id)) => {
                review.id == *id
                    && matches!(
                        review.purpose,
                        ReviewPurpose::ManageAccess { recovery: true, .. }
                    )
                    && !matches!(review.phase, ExportPhase::Opening)
                    && review.cancel_available
            }
            (Screen::AddFile(upload), Control::ChooseUpload(id)) => {
                upload.id == *id
                    && !self.upload_cancelled(upload)
                    && upload.choose_available
                    && matches!(upload.phase, AddFilePhase::Ready)
                    && upload.directory.is_some()
                    && upload.source.is_none()
            }
            (Screen::AddFile(upload), Control::AddFile(id, confirmation)) => {
                upload.id == *id
                    && !self.upload_cancelled(upload)
                    && upload.add_available
                    && matches!(upload.phase, AddFilePhase::Ready)
                    && upload.directory.is_some()
                    && upload.confirmation == Some(*confirmation)
                    && upload
                        .source
                        .as_ref()
                        .is_some_and(|source| source.size <= upload.max_file_bytes)
            }
            (Screen::AddFile(upload), Control::GetUpload(id)) => {
                upload.id == *id && !self.upload_cancel_waiting(upload) && upload.get_available
            }
            (Screen::AddFile(upload), Control::CancelUpload(id)) => {
                upload.id == *id && !self.upload_cancelled(upload) && upload.cancel_available
            }
            (Screen::AddFile(upload), Control::CloseUpload(id)) => {
                upload.id == *id && !self.upload_cancel_waiting(upload) && upload.close_available
            }
            (Screen::AddFile(upload), Control::UploadDetails(id, key)) => {
                upload.id == *id && upload.key == *key
            }
            (Screen::Browse(listing), Control::Back(id)) => {
                listing.id == *id && listing.back_available
            }
            (Screen::Browse(listing), Control::Parent(id)) => {
                listing.id == *id && listing.browse_available && listing.parent.is_some()
            }
            (Screen::Browse(listing), Control::RefreshListing(id)) => {
                listing.id == *id && listing.refresh_available
            }
            (Screen::Browse(listing), Control::More(id, cursor)) => {
                listing.id == *id
                    && listing.browse_available
                    && listing.next_cursor.as_ref() == Some(cursor)
            }
            (Screen::Browse(listing), Control::Entry(id, handle)) => {
                listing.id == *id
                    && matches!(listing.state, CatalogState::Ready)
                    && listing
                        .entries
                        .iter()
                        .filter(|entry| &entry.handle == handle)
                        .count()
                        == 1
                    && listing.entries.iter().any(|entry| {
                        &entry.handle == handle
                            && entry.validate().is_ok()
                            && if entry.directory {
                                listing.browse_available
                            } else {
                                listing.save_copy_available
                            }
                    })
            }
            (Screen::Browse(listing), Control::CancelCopy(id)) => listing
                .copy
                .as_ref()
                .is_some_and(|copy| copy.id == *id && copy.cancel_available),
            _ => false,
        }
    }

    pub fn update(&mut self, message: Message) -> (Task<Message>, Option<Intent>) {
        let Message::Activate(target) = message;
        if self.resolve(target.clone()).is_none() {
            return (Task::none(), None);
        }
        let control = target.control;
        let operation = match &control {
            Control::UploadDetails(id, key) => {
                self.expanded_upload = if self.upload_expanded(*id, key) {
                    None
                } else {
                    Some((*id, key.clone()))
                };
                self.semantic_revision = OpaqueId::new();
                return (keyboard::focus_if_present(self.id(&control)), None);
            }
            Control::AdditionRecoveryDetails(row) => {
                if let Some(index) = self
                    .expanded_addition_recovery
                    .iter()
                    .position(|current| current == row)
                {
                    self.expanded_addition_recovery.remove(index);
                } else {
                    self.expanded_addition_recovery.push(row.clone());
                }
                self.semantic_revision = OpaqueId::new();
                return (keyboard::focus_if_present(self.id(&control)), None);
            }
            Control::CheckAdditions(key) => {
                self.return_focus = Some(Control::CheckAdditions(key.clone()));
                Operation::CheckAdditions(key.clone())
            }
            Control::ChooseUpload(id)
            | Control::AddFile(id, _)
            | Control::GetUpload(id)
            | Control::CancelUpload(id)
            | Control::CloseUpload(id) => {
                let Screen::AddFile(upload) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                let share = upload.key.clone();
                match &control {
                    Control::ChooseUpload(_) => Operation::ChooseUpload { upload: *id, share },
                    Control::AddFile(_, confirmation) => Operation::AddFile {
                        upload: *id,
                        share,
                        confirmation: *confirmation,
                    },
                    Control::GetUpload(_) => Operation::GetUpload { upload: *id, share },
                    Control::CancelUpload(_) => {
                        self.cancelled_upload = Some((*id, share.clone()));
                        Operation::CancelUpload { upload: *id, share }
                    }
                    _ => {
                        self.return_focus = Some(Control::CheckAdditions(share.clone()));
                        Operation::CloseUpload { upload: *id, share }
                    }
                }
            }
            Control::ChangeAdditions(id) => {
                let Screen::Review(review) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                let Some(AdditionsPreparation::Available {
                    policy_revision, ..
                }) = review.additions
                else {
                    return (Task::none(), None);
                };
                let Some(choices) = review.access.as_ref() else {
                    return (Task::none(), None);
                };
                let policy = choices.policy.clone();
                let entry = if policy.ceiling.read {
                    Control::AdditionsConsent(*id)
                } else {
                    Control::AdditionsReadEnabled(*id)
                };
                self.additions_draft = Some((
                    *id,
                    review.key.clone(),
                    policy_revision,
                    AdditionsDraft {
                        policy,
                        consent: false,
                    },
                ));
                self.semantic_revision = OpaqueId::new();
                return (
                    iced::advanced::widget::operate(
                        iced::advanced::widget::operation::scrollable::scroll_to(
                            self.scroll_id.clone(),
                            iced::widget::scrollable::AbsoluteOffset {
                                x: Some(0.0),
                                y: Some(0.0),
                            },
                        ),
                    )
                    .chain(keyboard::focus_if_present(self.id(&entry))),
                    None,
                );
            }
            Control::CancelAdditionsEdit(id) => {
                self.additions_draft = None;
                self.semantic_revision = OpaqueId::new();
                let restore = [Control::ChangeAdditions(*id), Control::CancelReview(*id)]
                    .into_iter()
                    .find(|control| self.eligible(control));
                return (
                    restore.map_or_else(Task::none, |control| {
                        keyboard::focus_if_present(self.id(&control))
                    }),
                    None,
                );
            }
            Control::AdditionsReadEnabled(_) | Control::AdditionsConsent(_) => {
                let Some((_, _, _, draft)) = self.additions_draft.as_mut() else {
                    return (Task::none(), None);
                };
                if matches!(control, Control::AdditionsReadEnabled(_)) {
                    draft.policy.ceiling.read = !draft.policy.ceiling.read;
                    if !draft.policy.ceiling.read {
                        draft.policy.ceiling.write = false;
                        draft.consent = false;
                    }
                } else {
                    draft.consent = !draft.consent;
                    draft.policy.ceiling.write = draft.consent;
                }
                self.semantic_revision = OpaqueId::new();
                return (keyboard::focus_if_present(self.id(&control)), None);
            }
            Control::AdditionsReadPrincipal(id, principal)
            | Control::AdditionsPrincipal(id, principal) => {
                let add_available = matches!(&self.projection.screen, Screen::Review(review)
                    if review.access.as_ref().is_some_and(|choices| choices.options.iter()
                        .any(|option| option.principal == *principal && option.add_available)));
                let Some((_, _, _, draft)) = self.additions_draft.as_mut() else {
                    return (Task::none(), None);
                };
                if matches!(control, Control::AdditionsReadPrincipal(..)) {
                    if let Some(index) = draft
                        .policy
                        .grants
                        .iter()
                        .position(|grant| grant.principal == *principal)
                    {
                        if draft.policy.grants[index].rights.read || !add_available {
                            draft.policy.grants.remove(index);
                        } else {
                            draft.policy.grants[index].rights = FolderRights {
                                read: true,
                                write: false,
                            };
                        }
                    } else {
                        draft.policy.grants.push(FolderGrant {
                            principal: principal.clone(),
                            rights: FolderRights {
                                read: true,
                                write: false,
                            },
                        });
                        draft
                            .policy
                            .grants
                            .sort_by(|a, b| a.principal.cmp(&b.principal));
                    }
                } else {
                    let Some(grant) = draft
                        .policy
                        .grants
                        .iter_mut()
                        .find(|grant| grant.principal == *principal)
                    else {
                        return (Task::none(), None);
                    };
                    grant.rights.write = !grant.rights.write;
                }
                self.semantic_revision = OpaqueId::new();
                let restore = [
                    control.clone(),
                    Control::PrepareAdditions(*id),
                    Control::AdditionsReadEnabled(*id),
                    Control::CancelReview(*id),
                ]
                .into_iter()
                .find(|target| self.eligible(target));
                return (
                    restore.map_or_else(Task::none, |target| {
                        keyboard::focus_if_present(self.id(&target))
                    }),
                    None,
                );
            }
            Control::PrepareAdditions(id) => {
                let Screen::Review(review) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                let Some(draft) = self.additions_draft(review) else {
                    return (Task::none(), None);
                };
                let policy = draft.policy.clone();
                self.pending_additions = Some((*id, review.key.clone()));
                Operation::PrepareAdditions {
                    review: *id,
                    share: review.key.clone(),
                    policy,
                }
            }
            Control::StartAdditions(id, confirmation) => {
                let Screen::Review(review) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                self.return_focus = Some(Control::Details(review.key.clone()));
                Operation::StartAdditions {
                    review: *id,
                    share: review.key.clone(),
                    confirmation: *confirmation,
                }
            }
            Control::ChangeAccess(id) => {
                let Screen::Review(review) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                let Some(choices) = review.access.as_ref() else {
                    return (Task::none(), None);
                };
                let policy = choices.policy.clone();
                if matches!(
                    review.additions,
                    Some(AdditionsPreparation::Prepared { .. })
                ) {
                    self.invalidated_additions = Some(review.key.clone());
                }
                self.access_draft = Some((*id, review.key.clone(), policy));
                self.semantic_revision = OpaqueId::new();
                return (
                    iced::advanced::widget::operate(
                        iced::advanced::widget::operation::scrollable::scroll_to(
                            self.scroll_id.clone(),
                            iced::widget::scrollable::AbsoluteOffset {
                                x: Some(0.0),
                                y: Some(0.0),
                            },
                        ),
                    )
                    .chain(keyboard::focus_if_present(
                        self.id(&Control::AccessEnabled(*id)),
                    )),
                    None,
                );
            }
            Control::CancelAccessEdit(id) => {
                self.access_draft = None;
                self.semantic_revision = OpaqueId::new();
                let restore = [Control::ChangeAccess(*id), Control::CancelReview(*id)]
                    .into_iter()
                    .find(|target| self.eligible(target));
                return (
                    restore.map_or_else(Task::none, |target| {
                        keyboard::focus_if_present(self.id(&target))
                    }),
                    None,
                );
            }
            Control::AccessEnabled(_) => {
                let Some((_, _, draft)) = self.access_draft.as_mut() else {
                    return (Task::none(), None);
                };
                draft.ceiling.read = !draft.ceiling.read;
                if !draft.ceiling.read {
                    draft.ceiling.write = false;
                }
                self.semantic_revision = OpaqueId::new();
                return (keyboard::focus_if_present(self.id(&control)), None);
            }
            Control::AccessPrincipal(id, principal) => {
                let add_available = matches!(&self.projection.screen, Screen::Review(review)
                    if review.access.as_ref().is_some_and(|access| access.options.iter()
                        .any(|option| option.principal == *principal && option.add_available)));
                let Some((_, _, draft)) = self.access_draft.as_mut() else {
                    return (Task::none(), None);
                };
                if let Some(index) = draft
                    .grants
                    .iter()
                    .position(|grant| grant.principal == *principal)
                {
                    if draft.grants[index].rights.read || !add_available {
                        draft.grants.remove(index);
                    } else {
                        draft.grants[index].rights = FolderRights {
                            read: true,
                            write: false,
                        };
                    }
                } else {
                    draft.grants.push(FolderGrant {
                        principal: principal.clone(),
                        rights: FolderRights {
                            read: true,
                            write: false,
                        },
                    });
                    draft.grants.sort_by(|a, b| a.principal.cmp(&b.principal));
                }
                self.semantic_revision = OpaqueId::new();
                let restore = [
                    control.clone(),
                    Control::PreviewAccess(*id),
                    Control::AccessEnabled(*id),
                    Control::CancelReview(*id),
                ]
                .into_iter()
                .find(|target| self.eligible(target));
                return (
                    restore.map_or_else(Task::none, |target| {
                        keyboard::focus_if_present(self.id(&target))
                    }),
                    None,
                );
            }
            Control::PreviewAccess(id) => {
                let Screen::Review(review) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                let Some(policy) = self.access_draft(review).cloned() else {
                    return (Task::none(), None);
                };
                Operation::PreviewAccess {
                    review: *id,
                    share: review.key.clone(),
                    policy,
                }
            }
            Control::ManageAccess(key) => {
                self.return_focus = Some(Control::ManageAccess(key.clone()));
                Operation::ManageAccess(key.clone())
            }
            Control::ApplyAccess(id, preview) => {
                let Screen::Review(review) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                self.return_focus = Some(Control::ManageAccess(review.key.clone()));
                Operation::ApplyAccess {
                    review: *id,
                    share: review.key.clone(),
                    preview: *preview,
                }
            }
            Control::ReloadAccess(id) => {
                let Screen::Review(review) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                Operation::ReloadAccess {
                    review: *id,
                    share: review.key.clone(),
                }
            }
            Control::ReviewDetails(id, key) => {
                self.expanded_review = if self.review_expanded(*id, key) {
                    None
                } else {
                    Some((*id, key.clone()))
                };
                self.semantic_revision = OpaqueId::new();
                return (keyboard::focus_if_present(self.id(&control)), None);
            }
            Control::Details(key) => {
                if let Some(index) = self.expanded.iter().position(|entry| entry == key) {
                    self.expanded.remove(index);
                } else {
                    self.expanded.push(key.clone());
                }
                self.semantic_revision = OpaqueId::new();
                return (keyboard::focus_if_present(self.id(&control)), None);
            }
            Control::Stop(key) => {
                self.stop_review = Some(key.clone());
                self.semantic_revision = OpaqueId::new();
                return (
                    keyboard::focus_if_present(self.id(&Control::CancelStop(key.clone()))),
                    None,
                );
            }
            Control::CancelStop(key) => {
                self.stop_review = None;
                self.semantic_revision = OpaqueId::new();
                return (
                    keyboard::focus_if_present(self.id(&Control::Stop(key.clone()))),
                    None,
                );
            }
            Control::ConfirmStop(key) => {
                self.stop_review = None;
                Operation::Stop(key.clone())
            }
            Control::Choose => Operation::ChooseFolder,
            Control::InspectRecovery(key) => Operation::InspectRecovery(key.clone()),
            Control::RetireEmptyRecovery(id) => {
                let Screen::Review(review) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                Operation::RetireEmptyRecovery {
                    review: *id,
                    share: review.key.clone(),
                }
            }
            Control::Refresh => Operation::Refresh,
            Control::Browse(key) => Operation::Browse(key.clone()),
            Control::Start(id) | Control::CancelReview(id) => {
                let Screen::Review(review) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                if matches!(control, Control::Start(_)) {
                    self.return_focus = Some(Control::Details(review.key.clone()));
                    Operation::Start {
                        review: *id,
                        share: review.key.clone(),
                    }
                } else {
                    if let ReviewPurpose::ManageAccess { editor, .. } = review.purpose {
                        self.return_focus = Some(Control::ManageAccess(review.key.clone()));
                        Operation::CancelAccess {
                            review: *id,
                            editor,
                            share: review.key.clone(),
                        }
                    } else {
                        self.pending_additions = None;
                        self.return_focus = Some(
                            if matches!(&review.purpose,
                            ReviewPurpose::InspectRecovery { report: Some(report) }
                                if report.empty_cleanup == Some(EmptyRecoveryState::Completed))
                            {
                                Control::Refresh
                            } else if matches!(
                                review.purpose,
                                ReviewPurpose::InspectRecovery { .. }
                            ) {
                                Control::InspectRecovery(review.key.clone())
                            } else {
                                Control::Choose
                            },
                        );
                        Operation::CancelReview {
                            review: *id,
                            share: review.key.clone(),
                        }
                    }
                }
            }
            Control::Back(id) => {
                let Screen::Browse(listing) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                self.return_focus = Some(Control::Browse(listing.share.clone()));
                Operation::LeaveBrowser {
                    listing: *id,
                    share: listing.share.clone(),
                }
            }
            Control::Parent(id)
            | Control::RefreshListing(id)
            | Control::More(id, _)
            | Control::Entry(id, _) => {
                let Screen::Browse(listing) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                match &control {
                    Control::Entry(_, handle) => {
                        let Some(entry) = listing
                            .entries
                            .iter()
                            .find(|entry| &entry.handle == handle)
                            .cloned()
                        else {
                            return (Task::none(), None);
                        };
                        if entry.directory {
                            Operation::List {
                                listing: *id,
                                share: listing.share.clone(),
                                directory: entry.handle,
                                cursor: None,
                            }
                        } else {
                            Operation::SaveCopy {
                                listing: *id,
                                share: listing.share.clone(),
                                item: entry,
                            }
                        }
                    }
                    Control::Parent(_) => {
                        let Some((_, directory)) = &listing.parent else {
                            return (Task::none(), None);
                        };
                        Operation::List {
                            listing: *id,
                            share: listing.share.clone(),
                            directory: directory.clone(),
                            cursor: None,
                        }
                    }
                    Control::More(_, cursor) => Operation::List {
                        listing: *id,
                        share: listing.share.clone(),
                        directory: listing.directory_handle.clone(),
                        cursor: Some(cursor.clone()),
                    },
                    _ => Operation::List {
                        listing: *id,
                        share: listing.share.clone(),
                        directory: listing.directory_handle.clone(),
                        cursor: None,
                    },
                }
            }
            Control::CancelCopy(id) => {
                let Screen::Browse(listing) = &self.projection.screen else {
                    return (Task::none(), None);
                };
                Operation::CancelCopy {
                    listing: listing.id,
                    copy: *id,
                    share: listing.share.clone(),
                }
            }
        };
        self.pending = true;
        self.semantic_revision = OpaqueId::new();
        let task = match &operation {
            Operation::PrepareAdditions { review, .. } => {
                keyboard::focus_if_present(self.id(&Control::CancelReview(*review)))
            }
            Operation::ChooseUpload { upload, .. }
            | Operation::AddFile { upload, .. }
            | Operation::GetUpload { upload, .. } => {
                let cancel = Control::CancelUpload(*upload);
                if self.eligible(&cancel) {
                    keyboard::focus_if_present(self.id(&cancel))
                } else {
                    Task::none()
                }
            }
            _ => Task::none(),
        };
        (
            task,
            Some(Intent {
                scope: self.projection.scope.clone(),
                projection_revision: self.projection.revision,
                operation,
            }),
        )
    }

    fn collect_ids(&mut self) {
        let mut controls = vec![Control::Choose, Control::Refresh];
        for row in &self.projection.own {
            controls.extend([
                Control::Details(row.key.clone()),
                Control::InspectRecovery(row.key.clone()),
                Control::Stop(row.key.clone()),
                Control::CancelStop(row.key.clone()),
                Control::ConfirmStop(row.key.clone()),
                Control::ManageAccess(row.key.clone()),
            ]);
        }
        for row in &self.projection.available {
            controls.extend([
                Control::Details(row.key.clone()),
                Control::Browse(row.key.clone()),
                Control::CheckAdditions(row.key.clone()),
            ]);
        }
        controls.extend(
            self.projection
                .addition_recovery
                .iter()
                .cloned()
                .map(Control::AdditionRecoveryDetails),
        );
        match &self.projection.screen {
            Screen::AddFile(upload) => {
                controls.extend([
                    Control::ChooseUpload(upload.id),
                    Control::GetUpload(upload.id),
                    Control::CancelUpload(upload.id),
                    Control::CloseUpload(upload.id),
                    Control::UploadDetails(upload.id, upload.key.clone()),
                ]);
                if let Some(confirmation) = upload.confirmation {
                    controls.push(Control::AddFile(upload.id, confirmation));
                }
            }
            Screen::Review(review) => {
                controls.extend([
                    Control::Start(review.id),
                    Control::RetireEmptyRecovery(review.id),
                    Control::CancelReview(review.id),
                    Control::ReviewDetails(review.id, review.key.clone()),
                    Control::ChangeAccess(review.id),
                    Control::AccessEnabled(review.id),
                    Control::PreviewAccess(review.id),
                    Control::CancelAccessEdit(review.id),
                    Control::ReloadAccess(review.id),
                    Control::ChangeAdditions(review.id),
                    Control::AdditionsReadEnabled(review.id),
                    Control::AdditionsConsent(review.id),
                    Control::CancelAdditionsEdit(review.id),
                    Control::PrepareAdditions(review.id),
                ]);
                if let ReviewPurpose::ManageAccess {
                    preview: Some(preview),
                    ..
                } = review.purpose
                {
                    controls.push(Control::ApplyAccess(review.id, preview));
                }
                if let Some(AdditionsPreparation::Prepared { confirmation, .. }) = &review.additions
                {
                    controls.push(Control::StartAdditions(review.id, *confirmation));
                }
                if let Some(access) = &review.access {
                    for option in &access.options {
                        controls.extend([
                            Control::AccessPrincipal(review.id, option.principal.clone()),
                            Control::AdditionsReadPrincipal(review.id, option.principal.clone()),
                            Control::AdditionsPrincipal(review.id, option.principal.clone()),
                        ]);
                    }
                }
            }
            Screen::Browse(listing) => {
                controls.extend([
                    Control::Back(listing.id),
                    Control::Parent(listing.id),
                    Control::RefreshListing(listing.id),
                ]);
                controls.extend(
                    listing
                        .entries
                        .iter()
                        .map(|entry| Control::Entry(listing.id, entry.handle.clone())),
                );
                if let Some(cursor) = &listing.next_cursor {
                    controls.push(Control::More(listing.id, cursor.clone()));
                }
                if let Some(copy) = &listing.copy {
                    controls.push(Control::CancelCopy(copy.id));
                }
            }
            Screen::Overview => {}
        }
        // Preserve current rows through refresh and local disclosure, but do not
        // accumulate identities from every directory visited in this controller.
        let ids = match self.ids.get_mut() {
            Ok(ids) => ids,
            Err(poisoned) => poisoned.into_inner(),
        };
        ids.retain(|(key, _, _)| controls.contains(key));
        for control in controls {
            if !ids.iter().any(|(key, _, _)| key == &control) {
                ids.push((control, Id::unique(), Id::unique()));
            }
        }
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    fn projection() -> Projection {
        Projection {
            scope: Scope {
                controller: OpaqueId::new(),
                account_id: "owned-widget-account".into(),
                generation: 1,
            },
            revision: 1,
            catalog: CatalogState::Ready,
            own: Vec::new(),
            available: Vec::new(),
            addition_recovery: Vec::new(),
            pending_notifications: 0,
            choose_available: true,
            refresh_available: true,
            screen: Screen::Overview,
        }
    }

    #[test]
    fn control_ids_preserve_focus_identity_without_granting_action_authority() {
        let mut state = State::new(projection());
        let choose = state.id(&Control::Choose);
        let choose_semantic = state.semantic_id(&Control::Choose);
        let absent = Control::Entry(OpaqueId::new(), "unlisted-file".into());
        let absent_id = state.id(&absent);
        let absent_semantic = state.semantic_id(&absent);
        assert_eq!(state.id(&absent), absent_id);
        assert_eq!(state.semantic_id(&absent), absent_semantic);
        assert_ne!(absent_id, absent_semantic);
        assert_ne!(absent_id, choose);
        assert!(state.target(&absent).is_none());
        let stale = SemanticTarget {
            scope: state.projection.scope.clone(),
            revision: state.semantic_revision,
            control: absent.clone(),
        };
        assert!(state.resolve(stale.clone()).is_none());
        let (_, intent) = state.update(Message::Activate(stale.clone()));
        assert!(intent.is_none());
        assert!(!state.pending);

        let mut refreshed = state.projection.clone();
        refreshed.revision += 1;
        drop(state.observe(refreshed));
        assert_eq!(state.id(&Control::Choose), choose);
        assert_eq!(state.semantic_id(&Control::Choose), choose_semantic);
        assert_eq!(
            state.ids.get_mut().unwrap().len(),
            2,
            "obsolete controls are pruned"
        );
        assert!(state.resolve(stale).is_none());
        let refreshed_absent = state.id(&absent);
        assert_ne!(refreshed_absent, absent_id);
        assert!(state.target(&absent).is_none());
        let replacement = State::new(projection());
        assert_ne!(replacement.id(&Control::Choose), choose);
        let mut foreign = state.target(&Control::Choose).unwrap();
        foreign.scope = replacement.projection.scope.clone();
        assert!(state.resolve(foreign.clone()).is_none());
        assert!(state.update(Message::Activate(foreign)).1.is_none());
        assert!(!state.pending);

        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ids = state.ids.lock().unwrap();
                panic!("interrupt presentation identity registration");
            }))
            .is_err()
        );
        assert_eq!(state.id(&Control::Choose), choose);
        assert_eq!(state.semantic_id(&Control::Choose), choose_semantic);
        assert_eq!(state.id(&absent), refreshed_absent);
        assert!(state.target(&absent).is_none());
    }
}
