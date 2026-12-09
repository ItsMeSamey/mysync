//! Explicit recovery of saved folder setup. No backend work is dispatched here.
use super::*;
use centeralsync_core::PendingSyncCreation;
use iced::widget::column;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Cancel {
        id: u64,
        context: Context,
        expected: PendingSyncCreation,
    },
    ConfirmAccount {
        id: u64,
        context: Context,
        expected: PendingSyncCreation,
    },
}

impl Action {
    pub(super) fn expected(&self) -> &PendingSyncCreation {
        match self {
            Self::Cancel { expected, .. } | Self::ConfirmAccount { expected, .. } => expected,
        }
    }

    pub(super) fn id(&self) -> u64 {
        match self {
            Self::Cancel { id, .. } | Self::ConfirmAccount { id, .. } => *id,
        }
    }

    fn context(&self) -> &Context {
        match self {
            Self::Cancel { context, .. } | Self::ConfirmAccount { context, .. } => context,
        }
    }
}

/// Compare the entire opaque pending snapshot, including its persisted nonce.
/// A failed pending-state read never authorizes an action on an older listing.
pub(super) fn current(state: &State, expected: &PendingSyncCreation) -> bool {
    state.snapshot.as_ref().is_some_and(|snapshot| {
        snapshot.pending_error.is_none()
            && snapshot
                .pending_creations
                .iter()
                .filter(|entry| *entry == expected)
                .count()
                == 1
            && snapshot
                .pending_creations
                .iter()
                .filter(|entry| entry.set.id == expected.set.id)
                .count()
                == 1
    })
}

pub(super) fn manageable(state: &State, expected: &PendingSyncCreation) -> bool {
    current(state, expected)
        && state.context.as_ref().is_some_and(|context| {
            expected
                .set
                .account_id
                .as_deref()
                .is_none_or(|account| account == context.account_id)
        })
}

pub(super) fn retryable(state: &State, expected: &PendingSyncCreation) -> bool {
    manageable(state, expected) && !expected.requires_account_confirmation()
}

pub(super) fn confirmable(state: &State, expected: &PendingSyncCreation) -> bool {
    manageable(state, expected) && expected.requires_account_confirmation()
}

fn has_confirmed_attachment(state: &State, expected: &PendingSyncCreation) -> bool {
    state.snapshot.as_ref().is_some_and(|snapshot| {
        snapshot
            .sets
            .iter()
            .any(|set| set.id == expected.set.id && set.account_id.is_some())
    })
}

pub(super) fn cancelable(state: &State, expected: &PendingSyncCreation) -> bool {
    manageable(state, expected) && !has_confirmed_attachment(state, expected)
}

pub(super) fn reviewable_group(
    state: &State,
    expected: &PendingSyncCreation,
    group_id: &str,
) -> bool {
    retryable(state, expected)
        && expected.ready_for_sharing()
        && expected.set.mode.publishes()
        && expected
            .set
            .group_ids
            .iter()
            .filter(|id| id.as_str() == group_id)
            .count()
            == 1
        && discovery_ready(state)
        && state.snapshot.as_ref().is_some_and(|snapshot| {
            let groups = snapshot
                .groups
                .iter()
                .filter(|group| group.id == group_id)
                .collect::<Vec<_>>();
            groups.len() == 1
                && state
                    .context
                    .as_ref()
                    .is_some_and(|context| can_share_new_space(groups[0], &context.account_id))
        })
}

pub(super) fn ask_cancel(state: &mut State, expected: PendingSyncCreation) -> Task<Message> {
    if state.pending.is_some() || !no_form(state) || !cancelable(state, &expected) {
        return Task::none();
    }
    state.sequence = state.sequence.wrapping_add(1);
    let id = state.sequence;
    let set_id = expected.set.id.clone();
    let context = state.context.as_ref().unwrap().clone();
    state.pending_setup_action = Some(Action::Cancel {
        id,
        context,
        expected,
    });
    state.error = None;
    keyboard::focus_if_present(control_id(
        state,
        &format!("pending-review-cancel:{id}:{set_id}"),
    ))
}

pub(super) fn ask_confirm(state: &mut State, expected: PendingSyncCreation) -> Task<Message> {
    if state.pending.is_some() || !no_form(state) || !confirmable(state, &expected) {
        return Task::none();
    }
    state.sequence = state.sequence.wrapping_add(1);
    let id = state.sequence;
    let set_id = expected.set.id.clone();
    let context = state.context.as_ref().unwrap().clone();
    state.pending_setup_action = Some(Action::ConfirmAccount {
        id,
        context,
        expected,
    });
    state.error = None;
    keyboard::focus_if_present(control_id(
        state,
        &format!("pending-review-cancel:{id}:{set_id}"),
    ))
}

pub(super) fn review_matches(state: &State, id: u64, expected: &PendingSyncCreation) -> bool {
    state.pending.is_none()
        && state.pending_setup_action.as_ref().is_some_and(|action| {
            action.id() == id
                && action.expected() == expected
                && state.context.as_ref() == Some(action.context())
        })
}

pub(super) fn expected_cancel(state: &State, id: u64, expected: &PendingSyncCreation) -> bool {
    review_matches(state, id, expected)
        && cancelable(state, expected)
        && matches!(
            state.pending_setup_action.as_ref(),
            Some(Action::Cancel { .. })
        )
}

pub(super) fn expected_confirm(state: &State, id: u64, expected: &PendingSyncCreation) -> bool {
    review_matches(state, id, expected)
        && confirmable(state, expected)
        && matches!(
            state.pending_setup_action.as_ref(),
            Some(Action::ConfirmAccount { .. })
        )
}

pub(super) fn cancel_review(
    state: &mut State,
    id: u64,
    expected: PendingSyncCreation,
) -> Task<Message> {
    if !review_matches(state, id, &expected) {
        return Task::none();
    }
    let action = state.pending_setup_action.take().unwrap();
    state.error = None;
    let origin = match action {
        Action::Cancel { .. } if cancelable(state, &expected) => {
            format!("pending-cancel:{}", expected.set.id)
        }
        Action::ConfirmAccount { .. } if confirmable(state, &expected) => {
            format!("pending-confirm:{}", expected.set.id)
        }
        _ if discovery_ready(state) => "add".into(),
        _ => "refresh".into(),
    };
    keyboard::focus_if_present(control_id(state, &origin))
}

pub(super) fn view<'a>(state: &'a State, owner: &Accessibility) -> Element<'a, Message> {
    let Some(snapshot) = &state.snapshot else {
        return Space::new().height(0).into();
    };
    if snapshot.pending_creations.is_empty() && snapshot.pending_error.is_none() {
        return Space::new().height(0).into();
    }
    let mut body = column![text("Folder setup").size(20)].spacing(12);
    if let Some(error) = &snapshot.pending_error {
        body = body.push(semantic_adapter::readable(
            state, "pending-load-error", format!("Saved folder setup could not be read: {error}. Refresh to try reading it again. No setup action is available until this succeeds."), true,
            container(text(format!("Saved folder setup could not be read: {error}\nRefresh to try again."))
                .size(13).wrapping(text::Wrapping::WordOrGlyph))
                .padding(12).width(Length::Fill).style(super::super::super::inline_error_style),
        ));
    }
    let captions = std::cell::LazyCell::new(|| sharing::GroupCaptions::new(&snapshot.groups));
    for pending in &snapshot.pending_creations {
        let own = manageable(state, pending);
        let status = if !current(state, pending) {
            "Refresh to read the current saved setup before taking action"
        } else if pending.requires_account_confirmation() {
            "Confirm an account before finishing setup"
        } else if !own {
            "Return to this folder's account to manage setup"
        } else if has_confirmed_attachment(state, pending) {
            "An attachment is already listed; Retry checks saved setup recovery"
        } else if pending.ready_for_sharing() && !pending.set.group_ids.is_empty() {
            "Ready to review configured group access"
        } else {
            "Setup is unfinished"
        };
        let kind = if pending.creates_new_space() {
            "New sync space"
        } else {
            "Existing sync space"
        };
        let mut card = column![
            text(&pending.set.name).size(18).wrapping(text::Wrapping::WordOrGlyph),
            text(pending.set.local_root.display().to_string()).size(13).wrapping(text::Wrapping::WordOrGlyph),
            text(format!("{kind} · {} · {status}", pending.set.mode)).size(13).wrapping(text::Wrapping::WordOrGlyph),
            text("Saved setup needs attention. Retry checks its current state before finishing. Local files and existing shared resources are kept.").size(13),
        ].spacing(8);
        let primary = if pending.requires_account_confirmation() {
            control(
                state,
                owner,
                &format!("pending-confirm:{}", pending.set.id),
                "Review account",
                no_form(state) && confirmable(state, pending),
                Message::AskConfirmCreation(pending.clone()),
            )
        } else {
            control(
                state,
                owner,
                &format!("pending-retry:{}", pending.set.id),
                "Retry setup",
                no_form(state) && retryable(state, pending),
                Message::RetryCreation(pending.clone()),
            )
        };
        card = card.push(
            row![
                primary,
                control(
                    state,
                    owner,
                    &format!("pending-cancel:{}", pending.set.id),
                    "Cancel setup",
                    no_form(state) && cancelable(state, pending),
                    Message::AskCancelCreation(pending.clone())
                )
            ]
            .spacing(8),
        );
        let mut description = format!(
            "Saved folder setup {}. Local path {}. {kind}. Mode {}. {status}. Retry checks the saved setup before finishing. Local files and existing shared resources are kept.",
            pending.set.name,
            pending.set.local_root.display(),
            pending.set.mode
        );
        if pending.ready_for_sharing()
            && pending.set.mode.publishes()
            && !pending.set.group_ids.is_empty()
        {
            card = card.push(text("Review configured groups as needed, then choose Retry setup. Retry checks current access before finishing; it never approves sharing for you.").size(13));
            for group_id in &pending.set.group_ids {
                let (name, identity) = snapshot
                    .groups
                    .iter()
                    .find(|group| group.id == *group_id)
                    .map(|group| captions.for_group(group))
                    .unwrap_or(("Unavailable group", Some(group_id.as_str())));
                description.push_str(&format!(" Configured group {name}, ID {group_id}; this is not proof of an effective grant."));
                card = card.push(control_with_style(
                    state,
                    owner,
                    &format!("pending-sharing:{}:{group_id}", pending.set.id),
                    (&format!("Review sharing with {name}"), identity),
                    no_form(state) && reviewable_group(state, pending, group_id),
                    Message::ReviewPendingSharing(pending.clone(), group_id.clone()),
                    None,
                ));
            }
        }
        body = body.push(semantic_adapter::group(
            state,
            &format!("pending-row:{}", pending.set.id),
            description,
            container(card)
                .padding(12)
                .width(Length::Fill)
                .style(super::super::super::elevated_surface_style),
        ));
    }
    body.into()
}

pub(super) fn confirmation(state: &State) -> Element<'_, Message> {
    let Some(action) = &state.pending_setup_action else {
        return Space::new().height(0).into();
    };
    let expected = action.expected();
    let (heading, detail) = match action {
        Action::Cancel { .. } => (
            "Cancel folder setup?",
            if expected.restores_unconfirmed_attachment()
                && !expected.requires_account_confirmation()
            {
                "The original unconfirmed folder attachment will be restored only if its saved path and configuration still match. If restoration is unsafe, setup is kept for review. Local files, Provider resources and granted access are kept."
            } else {
                "This removes only saved setup from this device. Local files, Provider resources and any access already granted to groups are kept."
            },
        ),
        Action::ConfirmAccount { .. } => (
            "Confirm account for folder setup?",
            "This assigns the saved setup to the current account and attempts to finish it. The saved automatic-sync setting and mode apply once setup finishes. Requested group sharing still needs a separate review. If setup cannot finish, it remains saved for recovery.",
        ),
    };
    let mut description = format!(
        "{heading} {}. Local path {}. {detail}",
        expected.set.name,
        expected.set.local_root.display()
    );
    let mut body = column![
        text(heading).size(18),
        text(&expected.set.name)
            .size(15)
            .wrapping(text::Wrapping::WordOrGlyph),
        text(expected.set.local_root.display().to_string())
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph),
        text(detail).size(13)
    ]
    .spacing(10);
    if matches!(action, Action::ConfirmAccount { .. })
        && let Some(context) = &state.context
    {
        description.push_str(&format!(" Current account {}.", context.account_id));
        body = body.push(text(format!("Account: {}", wrapped_id(&context.account_id))).size(12));
    }
    if !current(state, expected) {
        body = body.push(text("This saved setup changed or could not be read. Cancel this review, refresh, and choose the current setup.").size(13));
        description.push_str(
            " The saved setup changed or could not be read. Confirmation is unavailable.",
        );
    }
    semantic_adapter::group(
        state,
        "pending-setup-confirmation",
        description,
        container(body)
            .padding(12)
            .width(Length::Fill)
            .style(super::super::super::elevated_surface_style),
    )
}

pub(super) fn actions<'a>(state: &'a State, owner: &Accessibility) -> Element<'a, Message> {
    let Some(action) = &state.pending_setup_action else {
        return Space::new().height(0).into();
    };
    let expected = action.expected();
    let review_id = action.id();
    let cancel = control(
        state,
        owner,
        &format!("pending-review-cancel:{review_id}:{}", expected.set.id),
        "Keep setup",
        true,
        Message::CancelCreationReview(review_id, expected.clone()),
    );
    let (id, label, enabled, message) = match action {
        Action::Cancel { .. } => (
            "pending-cancel-confirm",
            "Cancel setup",
            expected_cancel(state, review_id, expected),
            Message::ConfirmCancelCreation(review_id, expected.clone()),
        ),
        Action::ConfirmAccount { .. } => (
            "pending-account-confirm",
            "Confirm account",
            expected_confirm(state, review_id, expected),
            Message::ConfirmCreation(review_id, expected.clone()),
        ),
    };
    let confirm = control(
        state,
        owner,
        &format!("{id}:{review_id}:{}", expected.set.id),
        label,
        enabled,
        message,
    );
    row![Space::new().width(Length::Fill), cancel, confirm]
        .spacing(8)
        .into()
}
