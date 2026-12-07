//! Pending setup stays separate from configured folders and automatic sync.
use super::*;
use centeralsync_core::PendingSyncCreation;
use iced::advanced::widget::Id;
use smallthingz_sync_choice_review::setup;

#[cfg(test)]
#[path = "pending_tests.rs"]
pub(super) mod tests;

pub type PendingLoad = Result<Vec<PendingSyncCreation>, String>;

#[cfg(test)]
pub(super) fn admitted_close_fixture(fails: bool) -> (State, Message) {
    tests::admitted_close_fixture(fails)
}

#[derive(Debug, Default)]
pub(super) struct PendingUi {
    items: Vec<PendingSyncCreation>,
    load_error: Option<String>,
    open: bool,
    sequence: u64,
    review: Option<Review>,
    operation: Option<u64>,
    outcome: Option<String>,
    failed: bool,
    deferred_close: Option<iced::window::Id>,
    completed_close: Option<iced::window::Id>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Retry,
    Cancel,
}

#[derive(Clone, Debug)]
struct Review {
    ticket: u64,
    expected: PendingSyncCreation,
    action: Action,
    consumed: bool,
    account: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Completion {
    result: Result<Option<SyncSet>, String>,
    loaded: Result<Loaded, String>,
}

#[derive(Clone, Debug)]
pub enum PendingMessage {
    Open,
    Close,
    Review(PendingSyncCreation, Action),
    Share(PendingSyncCreation, String),
    Back(u64),
    Confirm(u64),
    Completed(u64, Completion),
}

pub(super) fn snapshot() -> PendingLoad {
    SyncEngine::open_default()
        .map_err(|error| error.to_string())?
        .pending_creations()
        .map_err(|error| error.to_string())
}

pub(super) async fn after<T>(
    future: impl std::future::Future<Output = Result<T, String>>,
) -> (Result<T, String>, PendingLoad) {
    let result = future.await;
    (result, snapshot())
}

pub(super) fn observe(state: &mut State, pending: PendingLoad) {
    match pending {
        Ok(items) => {
            state.pending_setup.items = items;
            state.pending_setup.load_error = None;
        }
        Err(error) => state.pending_setup.load_error = Some(error),
    }
}

pub(super) fn active(state: &State) -> bool {
    state.pending_setup.open
}

pub(super) fn accepts(message: &Message) -> bool {
    matches!(
        message,
        Message::Pending(_)
            | Message::CancelAdd
            | Message::MoveFocus(_)
            | Message::PageConfirmation(_)
            | Message::SystemAppearance(_)
            | Message::Resized(_)
    )
}

pub(super) fn creation_block(state: &State, path: &std::path::Path) -> Option<String> {
    if let Some(error) = &state.pending_setup.load_error {
        return Some(format!(
            "Pending setup could not be read: {error}. Refresh before creating another folder setup."
        ));
    }
    state.pending_setup.items.iter().any(|pending| pending.set.local_root == path)
        .then(|| "This folder already has a saved pending setup. Open Pending setup to finish or cancel that exact setup; do not create another copy.".into())
}

fn current(state: &State, expected: &PendingSyncCreation, action: Action) -> bool {
    state.pending_setup.load_error.is_none()
        && state
            .pending_setup
            .items
            .iter()
            .filter(|item| item.set.id == expected.set.id)
            .count()
            == 1
        && state
            .pending_setup
            .items
            .iter()
            .any(|item| item == expected)
        && if expected.requires_account_confirmation() {
            action == Action::Cancel || (state.online && state.account_id.is_some())
        } else {
            state.online
                && expected.set.account_id.is_some()
                && state.account_id.as_deref() == expected.set.account_id.as_deref()
        }
}

pub(super) fn sharing_origin_current(
    state: &State,
    expected: &PendingSyncCreation,
    group_id: &str,
) -> bool {
    current(state, expected, Action::Retry)
        && expected.ready_for_sharing()
        && expected.set.mode.publishes()
        && expected
            .set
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
                    .set
                    .account_id
                    .as_deref()
                    .is_some_and(|account| can_share_new_space(group, account))
        })
}

fn sharing_control(expected: &PendingSyncCreation, group_id: &str) -> String {
    format!("sync-pending-sharing:{expected:?}:{group_id}")
}

pub(super) fn return_from_sharing(
    state: &mut State,
    expected: &PendingSyncCreation,
    group_id: &str,
) -> Task<Message> {
    state.pending_setup.open = true;
    state.pending_setup.review = None;
    keyboard::focus(if sharing_origin_current(state, expected, group_id) {
        sharing_control(expected, group_id)
    } else {
        "sync-pending-close".into()
    })
}

pub(super) fn banner_command(state: &State) -> Option<setup::Command<'static, Message>> {
    if state.pending_setup.items.is_empty() && state.pending_setup.load_error.is_none() {
        return None;
    }
    let caption = if state.pending_setup.load_error.is_some() {
        "Pending setup needs attention".into()
    } else {
        format!("Pending setup ({})", state.pending_setup.items.len()).into()
    };
    Some(setup::Command {
        id: "sync-pending-open".into(), caption,
        message: (!state.busy).then_some(Message::Pending(PendingMessage::Open)),
    })
}

pub(super) fn update(state: &mut State, message: PendingMessage) -> Task<Message> {
    match message {
        PendingMessage::Open => {
            if state.busy {
                return Task::none();
            }
            state.pending_setup.open = true;
            state.pending_setup.review = None;
            state.pending_setup.outcome = None;
            state.pending_setup.failed = false;
            keyboard::focus("sync-pending-close")
        }
        PendingMessage::Close => {
            if state.pending_setup.operation.is_some() {
                return Task::none();
            }
            state.pending_setup.open = false;
            state.pending_setup.review = None;
            if !state.pending_setup.items.is_empty() || state.pending_setup.load_error.is_some() {
                keyboard::focus("sync-pending-open")
            } else if state.creating {
                keyboard::focus("sync-name")
            } else {
                focus_selected_folder(state)
            }
        }
        PendingMessage::Share(expected, group_id) => {
            if !active(state) || state.busy || !sharing_origin_current(state, &expected, &group_id)
            {
                return Task::none();
            }
            let task = sharing::begin_pending_review(state, expected, group_id);
            if sharing::active(state) {
                state.pending_setup.open = false;
                state.pending_setup.review = None;
            }
            task
        }
        PendingMessage::Review(expected, action) => {
            if !active(state) || state.busy || !current(state, &expected, action) {
                return Task::none();
            }
            state.pending_setup.sequence = state.pending_setup.sequence.wrapping_add(1);
            let ticket = state.pending_setup.sequence;
            state.pending_setup.review = Some(Review {
                ticket,
                expected,
                action,
                consumed: false,
                account: state.account_id.clone(),
            });
            state.pending_setup.outcome = None;
            state.pending_setup.failed = false;
            keyboard::focus(format!("sync-pending-back:{ticket}"))
        }
        PendingMessage::Back(ticket) => {
            if state.pending_setup.operation.is_some()
                || !state
                    .pending_setup
                    .review
                    .as_ref()
                    .is_some_and(|review| review.ticket == ticket)
            {
                return Task::none();
            }
            state.pending_setup.review = None;
            keyboard::focus("sync-pending-close")
        }
        PendingMessage::Confirm(ticket) => {
            let Some(review) = state.pending_setup.review.as_ref() else {
                return Task::none();
            };
            if state.busy
                || review.ticket != ticket
                || review.consumed
                || !current(state, &review.expected, review.action)
                || (review.action == Action::Retry && review.account != state.account_id)
            {
                return Task::none();
            }
            let review = state
                .pending_setup
                .review
                .as_mut()
                .expect("current pending review");
            review.consumed = true;
            let expected = review.expected.clone();
            let action = review.action;
            let account = review.account.clone();
            state.pending_setup.operation = Some(ticket);
            state.pending_setup.outcome = None;
            state.pending_setup.failed = false;
            state.busy = true;
            state.operation_label = Some(
                match action {
                    Action::Retry => "Finishing folder setup",
                    Action::Cancel => "Canceling pending setup",
                }
                .into(),
            );
            Task::perform(
                async move {
                    let result = async {
                        let mut engine =
                            SyncEngine::open_default().map_err(|error| error.to_string())?;
                        match action {
                            Action::Retry if expected.requires_account_confirmation() => {
                                let account = account.ok_or_else(|| {
                                    "Review the current account before confirming this setup"
                                        .to_string()
                                })?;
                                engine
                                    .confirm_pending_creation(&expected, &account)
                                    .await
                                    .map(Some)
                                    .map_err(|error| error.to_string())
                            }
                            Action::Retry => engine
                                .retry_creation(&expected)
                                .await
                                .map(Some)
                                .map_err(|error| error.to_string()),
                            Action::Cancel => engine
                                .cancel_creation(&expected)
                                .await
                                .map(|()| None)
                                .map_err(|error| error.to_string()),
                        }
                    }
                    .await;
                    Completion {
                        result,
                        loaded: load().await,
                    }
                },
                move |completion| Message::Pending(PendingMessage::Completed(ticket, completion)),
            )
        }
        PendingMessage::Completed(ticket, completion) => {
            if state.pending_setup.operation != Some(ticket) {
                return Task::none();
            }
            let Some(review) = state
                .pending_setup
                .review
                .as_ref()
                .filter(|review| review.ticket == ticket)
            else {
                return Task::none();
            };
            let expected = review.expected.clone();
            let action = review.action;
            state.pending_setup.operation = None;
            state.busy = false;
            state.operation_label = None;
            let succeeded = completion.result.is_ok();
            let result_text = match &completion.result {
                Ok(Some(_)) => "Folder setup completed. No additional sharing was approved by this action.".to_string(),
                Ok(None) if expected.restores_unconfirmed_attachment() => "Account confirmation canceled. Local files, existing folder attachments and Provider resources were kept. Existing sharing remains active.".to_string(),
                Ok(None) => "Pending setup canceled. Files and existing Provider resources were kept.".to_string(),
                Err(error) => format!("{error}\nThe result may be uncertain. Review the current pending setup before trying again."),
            };
            let refresh_error = match completion.loaded {
                Ok(loaded) => {
                    apply_loaded(state, loaded);
                    None
                }
                Err(error) => {
                    // Keep a known commit distinct from a failed refresh. A fresh
                    // account observation is required before another mutation.
                    if succeeded {
                        state.pending_setup.items.retain(|item| item != &expected);
                        if let Ok(Some(set)) = completion.result {
                            state.sets.retain(|old| old.id != set.id);
                            state.sets.push(set);
                        }
                    }
                    state.account_id = None;
                    state.groups.clear();
                    state.available.clear();
                    state.online = false;
                    state.pending_setup.load_error = Some(error.clone());
                    Some(error)
                }
            };
            state.pending_setup.outcome = Some(match refresh_error {
                Some(error) => format!(
                    "{result_text}\nRefresh failed: {error}. Close this panel and refresh before continuing."
                ),
                None => result_text,
            });
            state.pending_setup.failed = !succeeded;
            if succeeded {
                state.pending_setup.completed_close = state.pending_setup.deferred_close.take();
            } else {
                state.pending_setup.deferred_close = None;
            }
            // Retain the consumed review so neither error nor reload reactivates Confirm.
            if action == Action::Retry && succeeded {
                state.notice = state.pending_setup.outcome.clone();
            }
            keyboard::focus(format!("sync-pending-back:{ticket}"))
        }
    }
}

pub(super) fn defer_close(state: &mut State, window: iced::window::Id) -> bool {
    if state.pending_setup.operation.is_some() {
        state.pending_setup.deferred_close = Some(window);
        true
    } else {
        false
    }
}

pub(super) fn take_completed_close(state: &mut State) -> Option<iced::window::Id> {
    state.pending_setup.completed_close.take()
}

fn pending_details(expected: &PendingSyncCreation) -> setup::Folder<'_> {
    setup::Folder {
        name: &expected.set.name,
        identity: format!(
            "Folder: {}\nSpace ID: {}\nAccount: {}",
            expected.set.local_root.display(),
            expected.set.id,
            expected.set.account_id.as_deref().unwrap_or("Unconfirmed")
        )
        .into(),
        groups: format!(
            "Selected groups: {}",
            if expected.set.group_ids.is_empty() {
                "None".into()
            } else {
                expected.set.group_ids.join(", ")
            }
        )
        .into(),
        recovery: "This saved setup may need recovery. Finishing setup does not approve new group access.",
    }
}

pub(super) fn view(state: &State) -> Element<'_, Message> {
    let pending = &state.pending_setup;
    let page = setup::Page {
        title: "Pending folder setup",
        scroll: Id::new("sync-pending-details"),
        secondary: button::secondary,
        primary: primary_button_style,
        surface: raised_surface,
    };
    let load_error = pending.load_error.as_ref().map(|error| {
        format!("Pending setup could not be read: {error}. Close and refresh to reload it.").into()
    });

    let surface = if let Some(review) = &pending.review {
        let ticket = review.ticket;
        let retry = review.action == Action::Retry;
        let confirm = !state.busy
            && !review.consumed
            && current(state, &review.expected, review.action)
            && (!retry || review.account == state.account_id);
        setup::pending_confirmation(
            page,
            load_error,
            setup::Confirmation {
                folder: pending_details(&review.expected),
                account: (retry && review.expected.requires_account_confirmation()).then(|| {
                    format!(
                        "Account to confirm: {}",
                        review.account.as_deref().unwrap_or("Unavailable")
                    )
                    .into()
                }),
                question: match review.action {
                    Action::Retry => "Finish this exact saved setup? Centeral will verify the account, folder and resource identities before making it active.",
                    Action::Cancel if review.expected.restores_unconfirmed_attachment() => "Cancel this account confirmation? Local files and existing folder attachments will be kept. Any Provider resources already created and sharing already approved remain active; no grant is revoked.",
                    Action::Cancel => "Cancel this pending setup? Only its local pending record is removed. Local files and any Provider resources already created will be kept. Any sharing already approved remains active; no grant is revoked.",
                },
                outcome: pending.outcome.as_deref().map(|outcome| {
                    let palette = theme(state).palette();
                    (outcome, if pending.failed { palette.danger } else { palette.text })
                }),
                waiting: pending.deferred_close.is_some()
                    .then_some("Waiting for the setup operation before closing..."),
                back: setup::Command {
                    id: Id::from(format!("sync-pending-back:{ticket}")),
                    caption: "Back to pending setup".into(),
                    message: pending.operation.is_none()
                        .then_some(Message::Pending(PendingMessage::Back(ticket))),
                },
                confirm: setup::Command {
                    id: Id::from(format!("sync-pending-confirm:{ticket}")),
                    caption: match review.action {
                        Action::Retry => "Finish folder setup",
                        Action::Cancel if review.expected.restores_unconfirmed_attachment() => {
                            "Cancel account confirmation"
                        }
                        Action::Cancel => "Cancel pending setup",
                    }.into(),
                    message: confirm.then_some(Message::Pending(PendingMessage::Confirm(ticket))),
                },
            },
            keyboard::keyboard_control,
        )
    } else {
        let rows = pending.items.iter().map(|expected| {
            let retry_current = current(state, expected, Action::Retry);
            let can_cancel = !state.busy && current(state, expected, Action::Cancel);
            let review = |action| Message::Pending(PendingMessage::Review(expected.clone(), action));
            setup::Item {
                folder: pending_details(expected),
                sharing_hint: expected.ready_for_sharing().then_some(
                    "Review each selected group's access, then finish this setup. Existing sharing is not revoked.",
                ),
                groups: expected.set.group_ids.iter().map(move |group_id| setup::Command {
                    id: Id::from(sharing_control(expected, group_id)),
                    caption: format!("Review sharing\nGroup ID: {group_id}").into(),
                    message: (!state.busy && sharing_origin_current(state, expected, group_id))
                        .then(|| Message::Pending(PendingMessage::Share(expected.clone(), group_id.clone()))),
                }),
                retry: setup::Command {
                    id: Id::from(format!("sync-pending-retry:{expected:?}")),
                    caption: "Review and finish setup".into(),
                    message: (!state.busy && retry_current).then(|| review(Action::Retry)),
                },
                discard: setup::Command {
                    id: Id::from(format!("sync-pending-discard:{expected:?}")),
                    caption: if expected.restores_unconfirmed_attachment() {
                        "Review canceling account confirmation"
                    } else {
                        "Review canceling setup"
                    }.into(),
                    message: can_cancel.then(|| review(Action::Cancel)),
                },
                unavailable: (!retry_current)
                    .then_some("Refresh Centeral and review the account before finishing this setup."),
            }
        });
        setup::pending_list(
            page,
            load_error,
            (pending.items.is_empty() && pending.load_error.is_none())
                .then_some("No pending folder setup."),
            rows,
            setup::Command {
                id: Id::new("sync-pending-close"),
                caption: "Close".into(),
                message: pending.operation.is_none()
                    .then_some(Message::Pending(PendingMessage::Close)),
            },
            keyboard::keyboard_control,
        )
    };
    keyboard::navigation(None, surface)
}
