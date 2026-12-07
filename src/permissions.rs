//! Reviewed group permissions. Roles remain group-wide; resource identity is
//! checked atomically by the conditional Provider request, not by UI preflight.
use super::{GroupRecord, GroupRole, Message, Modal, State, features, management, service};
use centeral_sdk::managed_sync::ManagedSyncRequestRecord;
use centeral_sdk::protocol::{ConnectionStatus, ResourceKey, ResourceRecord};
use centeral_sdk::protocol::{ExpectedResourceIdentity, GroupAccessSnapshot};
use iced::Task;
use std::sync::Arc;

const PREPARING_FOLDER: &str = "Reviewing folder access";
const APPLYING_ACCESS: &str = "Updating reviewed access";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FolderIntent {
    pub provider: features::Context,
    pub attachment: features::managed::Attachment,
    pub request: ManagedSyncRequestRecord,
    pub group: GroupRecord,
    pub share: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FolderPreparation {
    pub id: u64,
    pub intent: FolderIntent,
    pub cancelled: bool,
}

#[derive(Clone)]
struct PinnedFolderClient(Arc<centeral_sdk::Client>);

impl std::fmt::Debug for PinnedFolderClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PinnedFolderClient")
            .finish_non_exhaustive()
    }
}
impl PartialEq for PinnedFolderClient {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for PinnedFolderClient {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FolderReview {
    intent: FolderIntent,
    access: GroupAccessSnapshot,
    client: Option<PinnedFolderClient>,
    consumed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Change {
    Role {
        member: String,
        role: GroupRole,
    },
    Member {
        member: String,
        add: bool,
    },
    Resource {
        resource: ResourceRecord,
        share: bool,
    },
    FolderBundle(Box<FolderReview>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Review {
    pub(super) id: u64,
    pub(super) group: GroupRecord,
    pub(super) change: Change,
    pub(super) provider: features::Context,
    pub(super) details_expanded: bool,
}

pub(super) fn role_label(role: GroupRole) -> &'static str {
    match role {
        GroupRole::Spectator => "Read only",
        GroupRole::Member => "Read & write",
        GroupRole::Admin => "Admin",
    }
}

fn unique<T>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

impl FolderIntent {
    fn validate_bundle(&self, resources: &[ResourceRecord]) -> Result<(), String> {
        self.request
            .intent
            .validate_for(&self.request.app_id)
            .map_err(|error| error.to_string())?;
        let mode = match self.attachment.mode {
            centeralsync_core::SyncMode::SendReceive => {
                centeral_sdk::managed_sync::ManagedSyncMode::SendReceive
            }
            centeralsync_core::SyncMode::SendOnly => {
                centeral_sdk::managed_sync::ManagedSyncMode::SendOnly
            }
            centeralsync_core::SyncMode::ReceiveOnly => {
                centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly
            }
        };
        if self.attachment.account_id != self.provider.account_id
            || self.request.intent.expected_account != self.provider.account_id
            || self.request.app_id != self.attachment.application_id
            || self.request.attachment_id.as_deref() != Some(self.attachment.id.as_str())
            || self.request.revision != self.attachment.revision
            || self.request.intent.descriptor.set_id() != self.attachment.sync_point_id
            || self.request.selected_mode != Some(mode)
            || !matches!(
                self.request.status,
                centeral_sdk::managed_sync::ManagedSyncStatus::Approved
                    | centeral_sdk::managed_sync::ManagedSyncStatus::Paused
                    | centeral_sdk::managed_sync::ManagedSyncStatus::Stopped
            )
            || self.attachment.needs_review
        {
            return Err(
                "This folder attachment changed. Refresh and review its current access.".into(),
            );
        }
        for expected in &self.request.intent.expected_bundle {
            if unique(resources.iter().filter(|record| record.key == expected.key))
                != Some(expected)
            {
                return Err("This folder's complete resource bundle changed. Refresh before reviewing access.".into());
            }
        }
        Ok(())
    }

    fn expected_resources(&self) -> Vec<ExpectedResourceIdentity> {
        self.request
            .intent
            .expected_bundle
            .iter()
            .map(|resource| ExpectedResourceIdentity {
                resource_id: resource.key.resource_id.clone(),
                expected_public_key: resource.public_key.clone(),
            })
            .collect()
    }

    fn origin_id(&self) -> String {
        features::managed_files_view::folder_access_control_id(
            &features::managed_files_view::FolderAccessIntent {
                context: self.provider.clone(),
                expected_attachment: self.attachment.clone(),
                expected_request: self.request.clone(),
                group_id: self.group.id.clone(),
                revoke: !self.share,
            },
        )
    }
}

impl Review {
    pub fn validate(&self, snapshot: &service::UiSnapshot) -> Result<(), String> {
        if !snapshot
            .local_public_key
            .eq_ignore_ascii_case(&self.provider.account_id)
        {
            return Err("The account changed. Close this review and open it again.".into());
        }
        let current = unique(
            snapshot
                .groups
                .iter()
                .filter(|group| group.id == self.group.id),
        )
        .ok_or("This group is unavailable or ambiguous. Refresh before reviewing access.")?;
        if current != &self.group {
            return Err("This group's people or resources changed. Close this review and inspect its current access.".into());
        }
        if !super::group_account_is_admin(current, &snapshot.local_public_key) {
            return Err("Only a verified group admin can change access.".into());
        }
        match &self.change {
            Change::Role { member, role } => {
                let target = unique(
                    current
                        .members
                        .iter()
                        .filter(|row| row.public_key.eq_ignore_ascii_case(member)),
                )
                .ok_or("This membership is unavailable or ambiguous.")?;
                if member.eq_ignore_ascii_case(&snapshot.local_public_key) {
                    return Err("Your own admin membership cannot be changed here.".into());
                }
                if target.role == *role {
                    return Err("This access level is already current.".into());
                }
            }
            Change::Member { member, add } => {
                if member.eq_ignore_ascii_case(&snapshot.local_public_key) {
                    return Err("Your own admin membership cannot be changed here.".into());
                }
                let members = current
                    .members
                    .iter()
                    .filter(|row| row.public_key.eq_ignore_ascii_case(member))
                    .count();
                if (*add && members != 0) || (!*add && members != 1) {
                    return Err("This membership changed. Review the current group.".into());
                }
                if *add
                    && unique(snapshot.people.iter().filter(|person| {
                        person.public_key.eq_ignore_ascii_case(member)
                            && person.status == ConnectionStatus::Connected
                    }))
                    .is_none()
                {
                    return Err("This connected account is no longer available.".into());
                }
            }
            Change::Resource { resource, share } => {
                if unique(
                    snapshot
                        .resources
                        .iter()
                        .filter(|row| row.key == resource.key),
                ) != Some(resource)
                {
                    return Err("This resource changed or is no longer available. Review its current identity.".into());
                }
                if current.resources.contains(&resource.key) == *share {
                    return Err("This sharing choice is already current.".into());
                }
            }
            Change::FolderBundle(folder) => {
                folder.intent.validate_bundle(&snapshot.resources)?;
                if folder.access.group != self.group || folder.intent.group != self.group {
                    return Err("The reviewed folder group changed.".into());
                }
                let count = folder
                    .intent
                    .request
                    .intent
                    .expected_bundle
                    .iter()
                    .filter(|resource| current.resources.contains(&resource.key))
                    .count();
                if (folder.intent.share && count == 3) || (!folder.intent.share && count == 0) {
                    return Err("This folder sharing choice is already current.".into());
                }
            }
        }
        Ok(())
    }

    fn provider_current(&self, state: &State) -> bool {
        state.feature_context.as_ref() == Some(&self.provider)
            && state
                .public_key
                .eq_ignore_ascii_case(&self.provider.account_id)
            && !state.logging_out
            && state.closing_window.is_none()
            && state.feature_retirement.is_none()
    }

    pub fn current(&self, state: &State) -> bool {
        self.provider_current(state)
            && match &self.change {
                Change::FolderBundle(folder) => {
                    super::managed_app::folder_access_current(state, &folder.intent)
                }
                _ => true,
            }
    }

    pub fn details(&self) -> String {
        let mut result = format!(
            "Group: {}\nGroup ID: {}\n\n",
            self.group.name, self.group.id
        );
        match &self.change {
            Change::Role { member, role } => result.push_str(&format!(
                "Account: {member}\nNew access: {}\nThis role applies to every resource in this group, including resources added later.\n\n", role_label(*role))),
            Change::Member { member, add } => result.push_str(&format!(
                "Account: {member}\n{}\n\n", if *add { "Add with Read only access to all current and future group resources." } else { "Remove the access supplied by this group." })),
            Change::Resource { resource, share } => result.push_str(&format!(
                "Resource: {}\nApp: {}\nResource ID: {}\nResource identity: {}\n{}\n\n",
                resource.display_name, resource.key.app_id, resource.key.resource_id, resource.public_key,
                if *share { "All group members receive access according to their roles. Future members receive this group access too." }
                else { "Remove this resource's grant from this group." })),
            Change::FolderBundle(folder) => {
                result.push_str(&format!("Folder: {}\nApp: {}\nFolder ID: {}\n{}\n\n",
                    folder.intent.request.intent.descriptor.name(), folder.intent.request.app_id,
                    folder.intent.attachment.sync_point_id,
                    if folder.intent.share { "Share all three folder resources with every group member according to their group role. Future members receive this access too." }
                    else { "Remove all three folder resource grants from this group." }));
                for resource in &folder.intent.request.intent.expected_bundle {
                    result.push_str(&format!("{}\nResource ID: {}\nIdentity: {}\n\n", resource.display_name, resource.key.resource_id, resource.public_key));
                }
                if folder.consumed { result.push_str("This review has been used. Close it and review current access again before another change.\n\n"); }
            }
        }
        result.push_str("Group members\n");
        for member in &self.group.members {
            result.push_str(&format!(
                "{} — {}\n",
                member.public_key,
                role_label(member.role)
            ));
        }
        result.push_str("\nCurrent shared resources\n");
        if self.group.resources.is_empty() {
            result.push_str("None\n");
        }
        for resource in &self.group.resources {
            result.push_str(&format!("{} / {}\n", resource.app_id, resource.resource_id));
        }
        result.push_str("\nAdmin can manage this group as well as read and write its data. Other groups can grant additional access. Removing access does not delete copies already received.");
        result
    }
}

/// Presentation of the pinned review, never a newly reconstructed permission payload.
pub(super) struct DecisionSummary {
    pub subject: String,
    pub application: String,
    pub group: String,
    pub roles: String,
    pub effect: &'static str,
    pub scope: Option<&'static str>,
    pub used: bool,
}

pub(super) fn folder_summary(
    review: &Review,
    apps: &[centeral_sdk::protocol::AppRecord],
) -> Option<DecisionSummary> {
    let (subject, app_id, share, scope, used) = match &review.change {
        Change::Resource { resource, share } => (
            resource.display_name.clone(),
            resource.key.app_id.as_str(),
            *share,
            None,
            false,
        ),
        Change::FolderBundle(folder) => (
            folder.intent.request.intent.descriptor.name().to_owned(),
            folder.intent.request.app_id.as_str(),
            folder.intent.share,
            Some(
                "Applies to this folder's files and sync records. This does not start sync, change its direction, or delete local files.",
            ),
            folder.consumed,
        ),
        _ => return None,
    };
    let application = unique(apps.iter().filter(|app| app.id == app_id))
        .map(|app| app.display_name.as_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(app_id)
        .to_owned();
    let roles = [GroupRole::Spectator, GroupRole::Member, GroupRole::Admin]
        .into_iter()
        .filter_map(|role| {
            let count = review
                .group
                .members
                .iter()
                .filter(|member| member.role == role)
                .count();
            (count > 0).then(|| format!("{count} {}", role_label(role)))
        })
        .collect::<Vec<_>>()
        .join(" · ");
    Some(DecisionSummary {
        subject,
        application,
        group: review.group.name.clone(),
        roles: if roles.is_empty() {
            "No configured group members".into()
        } else {
            format!("Configured group roles: {roles}")
        },
        effect: if share {
            "All group members receive access according to their group roles. Future members receive this access too."
        } else {
            "Remove only this group's grant. Other grants may still allow access, and copies already received remain."
        },
        scope,
        used,
    })
}

pub(super) fn apply_label(review: &Review) -> &'static str {
    match &review.change {
        Change::Resource { share, .. } => {
            if *share {
                "Grant access"
            } else {
                "Remove group access"
            }
        }
        Change::FolderBundle(folder) => {
            if folder.intent.share {
                "Grant access"
            } else {
                "Remove group access"
            }
        }
        _ => "Apply access",
    }
}

// Keep the existing disclosure action/ID; it now also covers a resource review.
pub(super) fn folder_details_expanded(review: &Review) -> Option<bool> {
    matches!(
        &review.change,
        Change::FolderBundle(_) | Change::Resource { .. }
    )
    .then_some(review.details_expanded)
}

fn details_context_current(state: &State, review: &Review) -> bool {
    state.snapshot_loaded
        && state.snapshot_error.is_none()
        && review.current(state)
        && state.feature_generation == review.provider.generation
        && review.validate(&state.snapshot).is_ok()
}

pub(super) fn visible_details_expanded(state: &State, review: &Review) -> bool {
    details_context_current(state, review) && folder_details_expanded(review) == Some(true)
}

pub(super) fn reconcile_details(state: &mut State) {
    let stale = state
        .pending_permission
        .as_ref()
        .is_some_and(|review| !details_context_current(state, review));
    if stale && let Some(review) = state.pending_permission.as_mut() {
        review.details_expanded = false;
    }
}

pub(super) fn can_toggle_folder_details(state: &State, id: u64, expanded: bool) -> bool {
    state.modal == Some(Modal::ReviewPermission)
        && state.pending_operation.is_none()
        && state.permission_close_window.is_none()
        && state.pending_permission.as_ref().is_some_and(|review| {
            review.id == id
                && details_context_current(state, review)
                && folder_details_expanded(review) == Some(expanded)
        })
}

pub(super) fn toggle_folder_details(state: &mut State, id: u64, expanded: bool) -> Task<Message> {
    if can_toggle_folder_details(state, id, expanded)
        && let Some(review) = state.pending_permission.as_mut()
    {
        review.details_expanded = !expanded;
        return super::keyboard::focus(format!("permission-folder-details:{id}"));
    }
    Task::none()
}

pub(super) fn preparation_details(state: &State) -> Option<String> {
    state
        .folder_permission_preparation
        .as_ref()
        .map(|preparation| {
            format!(
                "{}\nFolder: {}\nApp: {}\nGroup: {}\nNo access change has been sent.",
                if preparation.cancelled {
                    "Cancelling review; waiting for its read to finish."
                } else {
                    "Reading the current folder resources and group access…"
                },
                preparation.intent.request.intent.descriptor.name(),
                preparation.intent.request.app_id,
                preparation.intent.group.name
            )
        })
}

fn folder_review(
    id: u64,
    intent: FolderIntent,
    access: GroupAccessSnapshot,
    client: Option<PinnedFolderClient>,
) -> Review {
    Review {
        id,
        group: access.group.clone(),
        provider: intent.provider.clone(),
        details_expanded: false,
        change: Change::FolderBundle(Box::new(FolderReview {
            intent,
            access,
            client,
            consumed: false,
        })),
    }
}

pub(super) fn prepare_folder(state: &mut State, intent: FolderIntent) -> Task<Message> {
    if state.pending_operation.is_some()
        || state.folder_permission_preparation.is_some()
        || state.modal.is_some()
        || state.closing_window.is_some()
        || state.logging_out
        || state.feature_retirement.is_some()
        || state.service_runtime.is_none()
        || state.feature_context.as_ref() != Some(&intent.provider)
        || !super::managed_app::folder_access_current(state, &intent)
    {
        return Task::none();
    }
    let Some(id) = state.permission_review_sequence.checked_add(1) else {
        return super::validation_error(
            state,
            "Close and reopen the app before reviewing more access changes.",
        );
    };
    let projected = folder_review(
        id,
        intent.clone(),
        GroupAccessSnapshot {
            group: intent.group.clone(),
            revision: String::new(),
        },
        None,
    );
    if let Err(error) = projected.validate(&state.snapshot) {
        return super::validation_error(state, &error);
    }
    state.permission_review_sequence = id;
    state.pending_permission = None;
    state.folder_permission_preparation = Some(FolderPreparation {
        id,
        intent: intent.clone(),
        cancelled: false,
    });
    state.modal = Some(Modal::ReviewPermission);
    let read = super::begin_management_operation(
        state,
        PREPARING_FOLDER,
        Task::perform(prepare_folder_read(id, intent), move |result| {
            Message::FolderPermissionPrepared {
                id,
                result: Box::new(result),
            }
        }),
    );
    Task::batch([
        read,
        super::keyboard::focus_if_present(format!(
            "centeral-control-36:{}",
            super::keyboard_target(Some(&Message::CloseModal))
        )),
    ])
}

pub(super) fn cancel_folder_preparation(state: &mut State) -> Task<Message> {
    if let Some(preparation) = state.folder_permission_preparation.as_mut() {
        preparation.cancelled = true;
        return Task::none();
    }
    if state.pending_operation.is_none()
        && let Some(review) = &state.pending_permission
        && review.current(state)
        && let Change::FolderBundle(folder) = &review.change
    {
        return super::keyboard::focus_if_present(folder.intent.origin_id());
    }
    Task::none()
}

pub(super) fn folder_prepared(
    state: &mut State,
    id: u64,
    result: Result<Review, String>,
) -> Task<Message> {
    if state.pending_operation != Some(PREPARING_FOLDER)
        || !state
            .folder_permission_preparation
            .as_ref()
            .is_some_and(|preparation| preparation.id == id)
    {
        return Task::none();
    }
    let preparation = state
        .folder_permission_preparation
        .take()
        .expect("matched preparation");
    state.pending_operation = None;
    let current = state.feature_context.as_ref() == Some(&preparation.intent.provider)
        && !state.logging_out
        && state.closing_window.is_none()
        && state.feature_retirement.is_none()
        && super::managed_app::folder_access_current(state, &preparation.intent);
    if let Some(window) = state.permission_close_window.take() {
        state.modal = None;
        state.modal_error = None;
        return super::update_inner(state, Message::WindowCloseRequested(window));
    }
    if preparation.cancelled || !current {
        if state.modal == Some(Modal::ReviewPermission) {
            state.modal = None;
            state.modal_error = None;
        }
        let focus = if current {
            super::keyboard::focus_if_present(preparation.intent.origin_id())
        } else {
            Task::none()
        };
        return Task::batch([focus, super::continue_feature_retirement(state)]);
    }
    match result {
        Ok(review)
            if review.id == id
                && review.provider == preparation.intent.provider
                && matches!(&review.change, Change::FolderBundle(folder) if folder.intent == preparation.intent && folder.client.is_some() && !folder.consumed)
                && review.current(state)
                && review.validate(&state.snapshot).is_ok() =>
        {
            state.pending_permission = Some(review);
            state.modal_error = None;
            state.modal = Some(Modal::ReviewPermission);
            super::keyboard::focus_if_present(format!(
                "centeral-control-36:{}",
                super::keyboard_target(Some(&Message::CloseModal))
            ))
        }
        result => {
            state.modal = None;
            state.modal_error = None;
            state.status = Some((result.err().unwrap_or_else(|| "Folder access changed while it was being read. Refresh and review it again.".into()), false));
            super::keyboard::focus_if_present(preparation.intent.origin_id())
        }
    }
}

async fn prepare_folder_read(id: u64, intent: FolderIntent) -> Result<Review, String> {
    let client = centeral_sdk::Client::connect_to_endpoint(
        &intent.request.app_id,
        intent.provider.endpoint.clone(),
    )
    .await
    .map_err(|error| error.to_string())?;
    let client = PinnedFolderClient(Arc::new(client));
    let access = folder_preflight(&client.0, &intent).await?;
    Ok(folder_review(id, intent, access, Some(client)))
}

async fn folder_preflight(
    client: &centeral_sdk::Client,
    intent: &FolderIntent,
) -> Result<GroupAccessSnapshot, String> {
    let (account, _) = client.identity().await.map_err(|error| error.to_string())?;
    if account != intent.provider.account_id {
        return Err("The folder Provider account changed.".into());
    }
    let request = client
        .managed_folder_sync(intent.request.operation_id.clone())
        .await
        .map_err(|error| error.to_string())?;
    if request.as_ref() != Some(&intent.request) {
        return Err("The folder request changed. Refresh and review its current access.".into());
    }
    let resources = client
        .list_resources()
        .await
        .map_err(|error| error.to_string())?;
    intent.validate_bundle(&resources)?;
    let access = client
        .group_access_snapshot(&intent.group.id)
        .await
        .map_err(|error| error.to_string())?;
    if access.group != intent.group || access.revision.is_empty() {
        return Err("Group access changed. Refresh and review it again.".into());
    }
    let review = folder_review(0, intent.clone(), access.clone(), None);
    review.validate(&service::UiSnapshot {
        local_public_key: account,
        groups: vec![access.group.clone()],
        resources,
        ..Default::default()
    })?;
    Ok(access)
}

pub(super) fn open(state: &mut State, message: Message) -> Task<Message> {
    // Preserve the exact visible management target and its existing owner gates.
    if management::Target::from_message(&message)
        .and_then(|target| target.resolve(state))
        .is_none()
    {
        return Task::none();
    }
    let Some(provider) = state.feature_context.clone() else {
        return super::validation_error(
            state,
            "Wait for the local Provider before reviewing access.",
        );
    };
    let (group_id, change) = match message {
        Message::SetGroupRole(group, member, role) => (group, Change::Role { member, role }),
        Message::SetGroupMember(group, member, add) => (group, Change::Member { member, add }),
        Message::SetResourceShare(app_id, resource_id, group, share) => {
            let key = ResourceKey {
                app_id,
                resource_id,
            };
            let Some(resource) =
                unique(state.snapshot.resources.iter().filter(|row| row.key == key)).cloned()
            else {
                return super::validation_error(
                    state,
                    "This resource is unavailable or ambiguous. Refresh before reviewing access.",
                );
            };
            (group, Change::Resource { resource, share })
        }
        _ => return Task::none(),
    };
    let Some(group) = unique(
        state
            .snapshot
            .groups
            .iter()
            .filter(|group| group.id == group_id),
    )
    .cloned() else {
        return Task::none();
    };
    let Some(id) = state.permission_review_sequence.checked_add(1) else {
        return super::validation_error(
            state,
            "Close and reopen the app before reviewing more access changes.",
        );
    };
    let review = Review {
        id,
        group,
        change,
        provider,
        details_expanded: false,
    };
    if let Err(error) = review.validate(&state.snapshot) {
        return super::validation_error(state, &error);
    }
    state.permission_review_sequence = id;
    state.pending_permission = Some(review);
    state.modal_error = None;
    state.modal = Some(Modal::ReviewPermission);
    Task::none()
}

pub(super) fn can_confirm(state: &State, id: u64) -> bool {
    state.modal == Some(Modal::ReviewPermission)
        && state.pending_operation.is_none()
        && state.permission_close_window.is_none()
        && state.snapshot_loaded
        && state.snapshot_error.is_none()
        && state.pending_permission.as_ref().is_some_and(|review| {
            review.id == id && review.current(state) && review.validate(&state.snapshot).is_ok()
                && !matches!(&review.change, Change::FolderBundle(folder) if folder.consumed || folder.client.is_none())
        })
}

pub(super) fn has_pending_owner(state: &State) -> bool {
    (state.pending_operation == Some(PREPARING_FOLDER)
        && state.folder_permission_preparation.is_some())
        || (state.pending_operation == Some(APPLYING_ACCESS) && state.pending_permission.is_some())
}

pub(super) fn defer_close(state: &mut State, window: iced::window::Id) -> bool {
    if state.pending_operation == Some(PREPARING_FOLDER)
        && let Some(preparation) = state.folder_permission_preparation.as_mut()
    {
        preparation.cancelled = true;
        state.permission_close_window = Some(window);
        state.status = Some((
            "Waiting for the folder access review to finish before closing.".into(),
            true,
        ));
        #[cfg(target_os = "macos")]
        let _ = winit::platform::macos::cancel_pending_termination();
        return true;
    }
    if state.pending_operation != Some("Updating reviewed access")
        || state.pending_permission.is_none()
    {
        return false;
    }
    state.permission_close_window = Some(window);
    state.status = Some((
        "Waiting for the access update to finish before closing.".into(),
        true,
    ));
    // Preserve the admitted request and Provider until its real result arrives.
    #[cfg(target_os = "macos")]
    let _ = winit::platform::macos::cancel_pending_termination();
    true
}

pub(super) fn confirm(state: &mut State, id: u64) -> Task<Message> {
    if state.modal != Some(Modal::ReviewPermission) || state.pending_operation.is_some() {
        return Task::none();
    }
    let Some(review) = state
        .pending_permission
        .clone()
        .filter(|review| review.id == id && review.current(state))
    else {
        return Task::none();
    };
    if !state.snapshot_loaded || state.snapshot_error.is_some() {
        return Task::none(); // Preserve the original unconfirmed-result error while refresh is pending.
    }
    if let Err(error) = review.validate(&state.snapshot) {
        return super::validation_error(state, &error);
    }
    if matches!(&review.change, Change::FolderBundle(folder) if folder.consumed || folder.client.is_none())
    {
        return Task::none();
    }
    let task = super::begin_management_operation(
        state,
        APPLYING_ACCESS,
        Task::perform(apply(review), move |result| Message::PermissionFinished {
            id,
            result,
        }),
    );
    if state.pending_operation == Some(APPLYING_ACCESS)
        && let Some(Review {
            change: Change::FolderBundle(folder),
            ..
        }) = state.pending_permission.as_mut()
    {
        folder.consumed = true;
    }
    task
}

pub(super) fn finish(state: &mut State, id: u64, result: Result<String, String>) -> Task<Message> {
    if state.pending_operation != Some("Updating reviewed access")
        || !state
            .pending_permission
            .as_ref()
            .is_some_and(|review| review.id == id)
    {
        return Task::none();
    }
    // Completion owns the admitted job even if retirement replaced presentation.
    // Never leave the old job blocking the Provider join it is waiting for.
    if !state
        .pending_permission
        .as_ref()
        .is_some_and(|review| review.provider_current(state))
    {
        state.pending_operation = None;
        state.pending_permission = None;
        let deferred_close = state.permission_close_window.take();
        if state.modal == Some(Modal::ReviewPermission) {
            state.modal = None;
            state.modal_error = None;
        }
        match result {
            Ok(_) => {
                if let Some(window) = deferred_close {
                    // Restore the actual close intent before retirement can start
                    // a replacement Provider. The normal handler upgrades restart
                    // to exit and retains clipboard/owned cleanup responsibilities.
                    return super::update_inner(state, Message::WindowCloseRequested(window));
                }
            }
            Err(error) => {
                let diagnostic = if deferred_close.is_some() {
                    format!(
                        "The prior Provider's access update could not be confirmed, so closing paused. {error}"
                    )
                } else {
                    format!("The prior Provider's access update could not be confirmed: {error}")
                };
                if deferred_close.is_some() {
                    state.status = Some((diagnostic.clone(), false));
                }
                state.feature_shutdown_report = Some(match state.feature_shutdown_report.take() {
                    Some(previous) => format!("{previous}\n{diagnostic}"),
                    None => diagnostic,
                });
            }
        }
        return super::continue_feature_retirement(state);
    }
    if let Some(window) = state.permission_close_window.take() {
        match result {
            Ok(message) => {
                state.pending_operation = None;
                state.pending_permission = None;
                state.modal = None;
                state.modal_error = None;
                state.status = Some((message, true));
                return super::update_inner(state, Message::WindowCloseRequested(window));
            }
            Err(error) => {
                // An unknown mutation outcome is not successful closure. Keep its
                // review and error visible; a later close is an explicit new action.
                state.modal = Some(Modal::ReviewPermission);
                return super::update_inner(
                    state,
                    Message::AsyncFinished(Err(format!(
                        "The access update could not be confirmed, so closing paused. {error}"
                    ))),
                );
            }
        }
    }
    if result.is_ok() {
        state.pending_permission = None;
    }
    super::update_inner(state, Message::AsyncFinished(result))
}

async fn apply(review: Review) -> Result<String, String> {
    if let Change::FolderBundle(folder) = &review.change {
        if folder.consumed {
            return Err(
                "This folder review has already been used. Review current access again.".into(),
            );
        }
        let client = folder
            .client
            .as_ref()
            .ok_or("The folder review has no pinned Provider client.")?;
        let current = folder_preflight(&client.0, &folder.intent).await?;
        if current != folder.access {
            return Err("Group access changed. Open a fresh folder access review.".into());
        }
        let resources = folder.intent.expected_resources();
        // Descriptor/request comparisons above are preflight only. This request
        // atomically binds the group revision and all three resource identities.
        let result = if folder.intent.share {
            client
                .0
                .share_resources_if_current(
                    &folder.access.group.id,
                    &folder.access.revision,
                    &resources,
                )
                .await
        } else {
            client
                .0
                .unshare_resources_if_current(
                    &folder.access.group.id,
                    &folder.access.revision,
                    &resources,
                )
                .await
        };
        result.map_err(|error| format!("Folder access could not be confirmed. Close this review and inspect current access before another change. {error}"))?;
        return Ok("Folder group access updated".into());
    }
    let app_id = match &review.change {
        Change::Resource { resource, .. } => resource.key.app_id.as_str(),
        _ => super::UI_APP_ID,
    };
    // Bind to the reviewed runtime rather than following a replaced endpoint file.
    let client =
        centeral_sdk::Client::connect_to_endpoint(app_id, review.provider.endpoint.clone())
            .await
            .map_err(|error| error.to_string())?;
    let (account, _) = client.identity().await.map_err(|error| error.to_string())?;
    let groups = client.groups().await.map_err(|error| error.to_string())?;
    let people = if matches!(&review.change, Change::Member { add: true, .. }) {
        client.people().await.map_err(|error| error.to_string())?
    } else {
        Vec::new()
    };
    let resources = if matches!(&review.change, Change::Resource { .. }) {
        client
            .list_resources()
            .await
            .map_err(|error| error.to_string())?
    } else {
        Vec::new()
    };
    review.validate(&service::UiSnapshot {
        local_public_key: account,
        groups,
        people,
        resources,
        ..Default::default()
    })?;
    // Group preflight is useful feedback, not an atomic group-revision precondition.
    // Provider conditional resource operations do atomically reject identity replacement.
    match review.change {
        Change::Role { member, role } => {
            client.set_group_role(&review.group.id, &member, role).await
        }
        Change::Member { member, add: true } => {
            client
                .add_group_member(&review.group.id, &member, GroupRole::Spectator)
                .await
        }
        Change::Member { member, add: false } => {
            client.remove_group_member(&review.group.id, &member).await
        }
        Change::Resource {
            resource,
            share: true,
        } => {
            client
                .share_resource_if_current(
                    &review.group.id,
                    &resource.key.resource_id,
                    &resource.public_key,
                )
                .await
        }
        Change::FolderBundle(_) => unreachable!("folder bundle dispatched above"),
        Change::Resource {
            resource,
            share: false,
        } => {
            client
                .unshare_resource_if_current(
                    &review.group.id,
                    &resource.key.resource_id,
                    &resource.public_key,
                )
                .await
        }
    }
    .map_err(|error| error.to_string())?;
    Ok("Access updated".into())
}

#[cfg(test)]
pub(super) fn folder_presentation_fixture(
    id: u64,
    intent: FolderIntent,
    access: GroupAccessSnapshot,
) -> Review {
    // No Client means this projection cannot confirm or dispatch an access change.
    folder_review(id, intent, access, None)
}

#[cfg(test)]
#[path = "permissions_tests.rs"]
mod tests;
