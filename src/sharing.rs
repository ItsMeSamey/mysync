//! Explicit review of one complete folder grant. No background grant or revoke.
use super::*;
use centeral_sdk::protocol::GroupRole;
use centeralsync_core::{PendingSyncCreation, SyncSharingDescription, SyncSharingReview};
use iced::widget::column;

#[derive(Default)]
pub(super) struct Sharing {
    sequence: u64,
    session: Option<Session>,
    reading: Option<iced::task::Handle>,
    deferred_close: Option<iced::window::Id>,
    completed_close: Option<iced::window::Id>,
}

impl std::fmt::Debug for Sharing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sharing")
            .field("sequence", &self.sequence)
            .field("session", &self.session)
            .field(
                "reading",
                &self.reading.as_ref().map(|handle| handle.is_aborted()),
            )
            .field("deferred_close", &self.deferred_close)
            .field("completed_close", &self.completed_close)
            .finish()
    }
}

#[derive(Debug)]
struct Session {
    ticket: u64,
    expected: SyncSet,
    pending: Option<PendingSyncCreation>,
    group_id: String,
    phase: Phase,
    capability: Option<SyncSharingReview>,
    description: Option<SyncSharingDescription>,
    error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Reading,
    Ready,
    Applying,
    Settled,
}

#[derive(Clone, Debug)]
pub enum SharingMessage {
    Review(SyncSet, String),
    Reviewed(u64, Result<Box<SyncSharingReview>, String>),
    Confirm(u64),
    Applied(u64, Result<(), String>),
    Cancel(u64),
}

pub(super) fn active(state: &State) -> bool {
    state.sharing.session.is_some()
}

pub(super) fn accepts(message: &Message) -> bool {
    matches!(
        message,
        Message::Sharing(_)
            | Message::CancelAdd
            | Message::MoveFocus(_)
            | Message::PageConfirmation(_)
            | Message::SystemAppearance(_)
            | Message::Resized(_)
    )
}

fn reviewable(state: &State, expected: &SyncSet, group_id: &str) -> bool {
    state.online
        && state.selected.as_deref() == Some(expected.id.as_str())
        && expected.mode.publishes()
        && state.account_id.as_deref() == expected.account_id.as_deref()
        && expected.account_id.is_some()
        && state
            .sets
            .iter()
            .filter(|set| set.id == expected.id)
            .count()
            == 1
        && state.sets.iter().any(|set| set == expected)
        && expected
            .group_ids
            .iter()
            .filter(|id| id.as_str() == group_id)
            .count()
            == 1
        && state
            .groups
            .iter()
            .filter(|group| group.id == group_id)
            .count()
            == 1
        && state.groups.iter().any(|group| {
            group.id == group_id
                && expected
                    .account_id
                    .as_deref()
                    .is_some_and(|account| can_share_new_space(group, account))
        })
}

fn current(state: &State, session: &Session) -> bool {
    origin_current(state, session)
        && session.description.as_ref().is_some_and(|description| {
            description.expected_set == session.expected
                && description.group.group.id == session.group_id
                && state
                    .groups
                    .iter()
                    .any(|group| group == &description.group.group)
        })
}

pub(super) fn control_id(set: &SyncSet, group_id: &str) -> String {
    format!("sync-review-sharing:{:?}:{group_id}", set)
}

pub(super) fn choices<'a>(state: &'a State, set: &'a SyncSet) -> Element<'a, Message> {
    let mut choices = column![
        text("Folder sharing").size(16),
        text("Selected groups are saved intentions. Review each group to share this folder's files, manifest and change log together. Existing grants stay active.")
            .size(12).wrapping(text::Wrapping::WordOrGlyph),
    ].spacing(8).width(Length::Fill);
    for group_id in &set.group_ids {
        let name = state
            .groups
            .iter()
            .find(|group| group.id == *group_id)
            .map_or(group_id.as_str(), |group| group.name.as_str());
        let action = (!state.busy && reviewable(state, set, group_id))
            .then(|| Message::Sharing(SharingMessage::Review(set.clone(), group_id.clone())));
        choices = choices.push(keyboard::keyboard_control_with_temporary_disable(
            control_id(set, group_id),
            action.clone(),
            state.syncing && reviewable(state, set, group_id),
            button(
                text(format!("Review sharing with {name}\nGroup ID: {group_id}"))
                    .size(13)
                    .wrapping(text::Wrapping::Glyph),
            )
            .style(button::secondary)
            .width(Length::Fill)
            .on_press_maybe(action),
        ));
    }
    if set.group_ids.is_empty() {
        choices = choices.push(
            text("No groups selected here. Linked devices are included automatically.").size(12),
        );
    } else if !set.mode.publishes() {
        choices =
            choices.push(text("Receive-only folders cannot publish new group grants.").size(12));
    } else {
        choices = choices.push(text("A current group admin can review sharing. Other group grants combine with this group's access.").size(12));
    }
    choices.into()
}

pub(super) fn cancel_current(state: &mut State) -> Task<Message> {
    let Some(ticket) = state.sharing.session.as_ref().map(|session| session.ticket) else {
        return Task::none();
    };
    update(state, SharingMessage::Cancel(ticket))
}

fn origin_current(state: &State, session: &Session) -> bool {
    match &session.pending {
        Some(pending) => {
            pending.set == session.expected
                && super::pending::sharing_origin_current(state, pending, &session.group_id)
        }
        None => reviewable(state, &session.expected, &session.group_id),
    }
}

pub(super) fn begin_pending_review(
    state: &mut State,
    expected: PendingSyncCreation,
    group_id: String,
) -> Task<Message> {
    // Pending setup may be opened over a retained failed-create/account draft.
    // Its exact pending origin owns this review; do not discard the draft.
    if state.busy
        || active(state)
        || !super::pending::sharing_origin_current(state, &expected, &group_id)
    {
        return Task::none();
    }
    start_review(state, expected.set.clone(), group_id, Some(expected))
}

fn start_review(
    state: &mut State,
    expected: SyncSet,
    group_id: String,
    pending: Option<PendingSyncCreation>,
) -> Task<Message> {
    state.sharing.sequence = state.sharing.sequence.wrapping_add(1);
    let ticket = state.sharing.sequence;
    state.sharing.session = Some(Session {
        ticket,
        expected: expected.clone(),
        pending: pending.clone(),
        group_id: group_id.clone(),
        phase: Phase::Reading,
        capability: None,
        description: None,
        error: None,
    });
    state.busy = true;
    state.operation_label = Some("Reading folder sharing".into());
    let (task, abort) = Task::perform(
        async move {
            let mut engine = SyncEngine::open_default().map_err(|error| error.to_string())?;
            match pending {
                Some(pending) => engine.review_pending_sharing(&pending, &group_id).await,
                None => engine.review_sharing(&expected, &group_id).await,
            }
            .map_err(|error| error.to_string())
        },
        move |result| Message::Sharing(SharingMessage::Reviewed(ticket, result.map(Box::new))),
    )
    .abortable();
    state.sharing.reading = Some(abort.abort_on_drop());
    Task::batch([
        task,
        keyboard::focus(format!("sync-sharing-cancel:{ticket}")),
    ])
}

pub(super) fn update(state: &mut State, message: SharingMessage) -> Task<Message> {
    match message {
        SharingMessage::Review(expected, group_id) => {
            if state.busy
                || active(state)
                || state.creating
                || state.account_review.is_some()
                || !reviewable(state, &expected, &group_id)
            {
                return Task::none();
            }
            start_review(state, expected, group_id, None)
        }
        SharingMessage::Reviewed(ticket, result) => {
            if !state
                .sharing
                .session
                .as_ref()
                .is_some_and(|session| session.ticket == ticket && session.phase == Phase::Reading)
            {
                return Task::none();
            }
            state.busy = false;
            state.operation_label = None;
            state.sharing.reading = None;
            let mut session = state.sharing.session.take().expect("matching review");
            match result {
                Ok(capability) => {
                    let capability = *capability;
                    let description = capability.description();
                    if capability.pending_creation() != session.pending.as_ref()
                        || description.expected_set != session.expected
                        || description.group.group.id != session.group_id
                        || !origin_current(state, &session)
                    {
                        session.error = Some(
                            "The account or saved folder changed. Close and review sharing again."
                                .into(),
                        );
                        session.phase = Phase::Settled;
                    } else {
                        if let Some(group) = state
                            .groups
                            .iter_mut()
                            .find(|group| group.id == session.group_id)
                        {
                            *group = description.group.group.clone();
                        }
                        session.description = Some(description.clone());
                        session.capability = Some(capability);
                        session.phase = Phase::Ready;
                    }
                }
                Err(error) => {
                    session.error = Some(error);
                    session.phase = Phase::Settled;
                }
            }
            state.sharing.session = Some(session);
            keyboard::focus(format!("sync-sharing-cancel:{ticket}"))
        }
        SharingMessage::Confirm(ticket) => {
            let Some(session) = state.sharing.session.as_ref() else {
                return Task::none();
            };
            if state.busy
                || session.ticket != ticket
                || session.phase != Phase::Ready
                || !current(state, session)
            {
                return Task::none();
            }
            let session = state.sharing.session.as_mut().expect("current review");
            let Some(capability) = session.capability.take() else {
                return Task::none();
            };
            // Consume before dispatch; an ambiguous failure never re-enables this token.
            session.phase = Phase::Applying;
            session.error = None;
            state.busy = true;
            state.operation_label = Some("Updating folder sharing".into());
            Task::perform(
                async move {
                    let mut engine =
                        SyncEngine::open_default().map_err(|error| error.to_string())?;
                    engine
                        .apply_sharing(&capability)
                        .await
                        .map_err(|error| error.to_string())
                },
                move |result| Message::Sharing(SharingMessage::Applied(ticket, result)),
            )
        }
        SharingMessage::Applied(ticket, result) => {
            let Some(session) = state
                .sharing
                .session
                .as_mut()
                .filter(|session| session.ticket == ticket && session.phase == Phase::Applying)
            else {
                return Task::none();
            };
            state.busy = false;
            state.operation_label = None;
            session.phase = Phase::Settled;
            match result {
                Ok(()) => {
                    state.notice = Some(
                        "The complete folder bundle was shared with the reviewed group.".into(),
                    );
                    state.sharing.completed_close = state.sharing.deferred_close.take();
                }
                Err(error) => {
                    session.error = Some(format!(
                        "{error}\nThe result may be uncertain. Close this review and review current sharing before trying again."
                    ));
                    // Keep an unknown result visible; a later ordinary Close remains available.
                    state.sharing.deferred_close = None;
                }
            }
            keyboard::focus(format!("sync-sharing-cancel:{ticket}"))
        }
        SharingMessage::Cancel(ticket) => {
            let Some(session) = state.sharing.session.as_ref() else {
                return Task::none();
            };
            if session.ticket != ticket || session.phase == Phase::Applying {
                return Task::none();
            }
            let expected = session.expected.clone();
            let pending = session.pending.clone();
            let group_id = session.group_id.clone();
            let was_reading = session.phase == Phase::Reading;
            // Retire ownership before canceling the read: an already queued
            // completion cannot reopen this dialog or release a later task.
            state.sharing.session = None;
            if let Some(abort) = state.sharing.reading.take() {
                abort.abort();
            }
            if was_reading {
                state.busy = false;
                state.operation_label = None;
            }
            match pending {
                Some(pending) => super::pending::return_from_sharing(state, &pending, &group_id),
                None => keyboard::focus(control_id(&expected, &group_id)),
            }
        }
    }
}

pub(super) fn defer_close(state: &mut State, window: iced::window::Id) -> bool {
    if state
        .sharing
        .session
        .as_ref()
        .is_some_and(|session| session.phase == Phase::Applying)
    {
        state.sharing.deferred_close = Some(window);
        true
    } else {
        false
    }
}

pub(super) fn take_completed_close(state: &mut State) -> Option<iced::window::Id> {
    state.sharing.completed_close.take()
}

fn description_view(description: &SyncSharingDescription) -> Element<'_, Message> {
    let mut body = column![
        text(format!("Folder: {}\nSpace ID: {}\nAccount: {}", description.expected_set.local_root.display(), description.expected_set.id,
            description.expected_set.account_id.as_deref().unwrap_or("Unconfirmed"))).wrapping(text::Wrapping::Glyph),
        text(format!("Group: {}\nGroup ID: {}", description.group.group.name, description.group.group.id)).wrapping(text::Wrapping::Glyph),
        text("Read & write permits changing and deleting data. Admin also manages the group's members and resources. Roles cover all group resources, including future additions. Future members receive this folder too. Other grants remain effective.").size(13),
        text("Group members").size(16),
    ].spacing(12).width(Length::Fill);
    for member in &description.group.group.members {
        let role = match member.role {
            GroupRole::Spectator => "Read only",
            GroupRole::Member => "Read & write",
            GroupRole::Admin => "Admin: read, write and manage this group",
        };
        body = body
            .push(text(format!("{}\n{role}", member.public_key)).wrapping(text::Wrapping::Glyph));
    }
    body = body.push(text("Existing group resources").size(16));
    for resource in &description.group.group.resources {
        body = body.push(
            text(format!("{} / {}", resource.app_id, resource.resource_id))
                .wrapping(text::Wrapping::Glyph),
        );
    }
    body = body.push(text("Folder bundle to share together").size(16));
    for resource in &description.bundle {
        body = body.push(
            text(format!(
                "{} / {}\nPublic key: {}",
                centeralsync_core::APP_ID,
                resource.resource_id,
                resource.expected_public_key
            ))
            .wrapping(text::Wrapping::Glyph),
        );
    }
    body.into()
}

pub(super) fn view(state: &State) -> Element<'_, Message> {
    let session = state
        .sharing
        .session
        .as_ref()
        .expect("active sharing review");
    let mut body = column![text("Review folder sharing").size(24)]
        .spacing(16)
        .width(Length::Fill);
    if let Some(description) = &session.description {
        body = body.push(description_view(description));
    }
    if let Some(error) = &session.error {
        body = body.push(text(error).size(14).wrapping(text::Wrapping::WordOrGlyph));
    }
    body = body.push(
        text(match session.phase {
            Phase::Reading => "Reading the current account, folder bundle and group access...",
            Phase::Ready if current(state, session) => {
                "Confirm only if this audience and access are correct."
            }
            Phase::Ready => "This review is stale. Cancel and review current sharing again.",
            Phase::Applying if state.sharing.deferred_close.is_some() => {
                "Waiting for the sharing result before closing..."
            }
            Phase::Applying => "Applying the reviewed folder grant...",
            Phase::Settled if session.error.is_none() && session.pending.is_some() => "Folder access updated. Return to pending setup and finish setup after reviewing every selected group.",
        Phase::Settled if session.error.is_none() => "Folder sharing updated.",
            Phase::Settled => "No automatic retry will be sent.",
        })
        .size(13)
        .wrapping(text::Wrapping::WordOrGlyph),
    );
    let cancel = (session.phase != Phase::Applying)
        .then_some(Message::Sharing(SharingMessage::Cancel(session.ticket)));
    let confirm = (!state.busy
        && session.phase == Phase::Ready
        && session.capability.is_some()
        && current(state, session))
    .then_some(Message::Sharing(SharingMessage::Confirm(session.ticket)));
    let controls = column![
        keyboard::keyboard_control(
            format!("sync-sharing-cancel:{}", session.ticket),
            cancel.clone(),
            button(if session.phase == Phase::Settled {
                "Close review"
            } else {
                "Cancel"
            })
            .style(button::secondary)
            .width(Length::Fill)
            .on_press_maybe(cancel)
        ),
        keyboard::keyboard_control(
            format!("sync-sharing-confirm:{}", session.ticket),
            confirm.clone(),
            button("Share folder with this group")
                .style(primary_button_style)
                .width(Length::Fill)
                .on_press_maybe(confirm)
        ),
    ]
    .spacing(8)
    .width(Length::Fill);
    keyboard::navigation(
        None,
        container(
            column![
                scrollable(body)
                    .id("sync-sharing-details")
                    .height(Length::Fill),
                controls,
            ]
            .spacing(12)
            .width(Length::Fill)
            .height(Length::Fill),
        )
        .padding(20)
        .style(raised_surface)
        .width(Length::Fill)
        .height(Length::Fill),
    )
}

// Append within ui::sharing. These fixtures never open a Provider or poll boot work.
// Applying has no capability because production has already moved it into its Task.
// This fixture tests reducer ownership, not successful admission or backend mutation.
#[cfg(test)]
pub(super) fn admitted_sharing_fixture_for_test() -> State {
    use centeral_sdk::protocol::{
        ExpectedResourceIdentity, GroupAccessSnapshot, GroupMember, ResourceKey,
    };
    let (mut state, boot_task) = super::boot();
    drop(boot_task);
    let account = "11".repeat(32);
    let group_id = "22".repeat(32);
    let expected = SyncSet {
        id: "33".repeat(16),
        name: "Unopened sharing fixture".into(),
        local_root: PathBuf::from("unopened-sharing-fixture"),
        account_id: Some(account.clone()),
        group_ids: vec![group_id.clone()],
        enabled: true,
        mode: centeralsync_core::SyncMode::SendReceive,
        resource_creation_pending: false,
        last_sync_ms: None,
        preserved_copies: vec![],
    };
    let group = GroupRecord {
        id: group_id.clone(),
        name: "Reviewed group".into(),
        members: vec![GroupMember {
            public_key: account.clone(),
            role: GroupRole::Admin,
        }],
        resources: vec![ResourceKey {
            app_id: "other.application".into(),
            resource_id: "existing-data".into(),
        }],
        created_at: 1,
    };
    let description = SyncSharingDescription {
        expected_set: expected.clone(),
        group: GroupAccessSnapshot {
            group: group.clone(),
            revision: "opaque-review-revision".into(),
        },
        bundle: ["files", "manifest", "entries"]
            .into_iter()
            .map(|part| ExpectedResourceIdentity {
                resource_id: format!("sync/{}/{part}", expected.id),
                expected_public_key: "44".repeat(32),
            })
            .collect(),
    };
    state.account_id = Some(account);
    state.selected = Some(expected.id.clone());
    state.sets = vec![expected.clone()];
    state.groups = vec![group];
    state.online = true;
    state.discovering = false;
    state.busy = true;
    state.syncing = false;
    state.operation_label = Some("Updating folder sharing".into());
    state.auto_sync.pending = false;
    state.auto_sync.due = Instant::now() + Duration::from_secs(60);
    state.sharing.sequence = 41;
    state.sharing.session = Some(Session {
        ticket: 41,
        expected,
        pending: None,
        group_id,
        phase: Phase::Applying,
        capability: None,
        description: Some(description),
        error: None,
    });
    state
}

#[cfg(test)]
pub(super) fn sharing_error_for_test(state: &State) -> Option<&str> {
    state
        .sharing
        .session
        .as_ref()
        .and_then(|session| session.error.as_deref())
}

#[cfg(test)]
#[path = "sharing_tests.rs"]
mod tests;
