//! Reviewed local sync direction, with exact folder and Provider ownership.
use super::*;
use centeralsync_core::SyncMode;
use iced::widget::column;
use std::sync::Arc;

#[cfg(test)]
#[path = "direction_tests.rs"]
mod tests;

#[derive(Default)]
pub(super) struct DirectionUi {
    sequence: u64,
    review: Option<Review>,
    reading: Option<iced::task::Handle>,
    deferred_close: Option<iced::window::Id>,
    completed_close: Option<iced::window::Id>,
}

impl std::fmt::Debug for DirectionUi {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DirectionUi")
            .field("sequence", &self.sequence)
            .field("review", &self.review)
            .field("reading", &self.reading.is_some())
            .field("deferred_close", &self.deferred_close)
            .field("completed_close", &self.completed_close)
            .finish()
    }
}

#[derive(Clone)]
pub struct ProviderPin(Arc<Client>);
impl std::fmt::Debug for ProviderPin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProviderPin(<private generation>)")
    }
}

#[derive(Debug)]
struct Review {
    ticket: u64,
    expected: SyncSet,
    chosen: SyncMode,
    provider: Option<ProviderPin>,
    phase: Phase,
    error: Option<String>,
    outcome: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Reading,
    Ready,
    Saving,
    Settled,
}

#[derive(Clone, Debug)]
pub struct Completion {
    result: Result<SyncSet, String>,
    loaded: Result<Loaded, String>,
}

#[derive(Clone, Debug)]
pub enum DirectionMessage {
    Open(SyncSet),
    Prepared(u64, Result<ProviderPin, String>),
    Choose(u64, SyncMode),
    Confirm(u64),
    Completed(u64, Completion),
    Cancel(u64),
}

pub(super) fn active(state: &State) -> bool {
    state.direction.review.is_some()
}
pub(super) fn accepts(message: &Message) -> bool {
    matches!(
        message,
        Message::Direction(_)
            | Message::CancelAdd
            | Message::MoveFocus(_)
            | Message::PageConfirmation(_)
            | Message::SystemAppearance(_)
            | Message::Resized(_)
    )
}

fn current(state: &State, expected: &SyncSet) -> bool {
    state.online
        && expected.account_id.is_some()
        && state.account_id.as_deref() == expected.account_id.as_deref()
        && state.selected.as_deref() == Some(expected.id.as_str())
        && !expected.resource_creation_pending
        && state
            .sets
            .iter()
            .filter(|set| set.id == expected.id)
            .count()
            == 1
        && state.sets.iter().any(|set| set == expected)
}

pub(super) fn control_id(set: &SyncSet) -> String {
    // Completed-work bookkeeping must not replace the focused control. Keep
    // configuration changes distinct; entry still carries the complete set.
    format!(
        "sync-direction:{:?}",
        (
            &set.id,
            &set.name,
            set.local_root.as_os_str().as_encoded_bytes(),
            &set.account_id,
            &set.group_ids,
            set.enabled,
            set.mode,
            set.resource_creation_pending,
        )
    )
}

pub(super) fn entry<'a>(state: &'a State, set: &'a SyncSet) -> Element<'a, Message> {
    let action = (!state.busy && current(state, set))
        .then(|| Message::Direction(DirectionMessage::Open(set.clone())));
    keyboard::keyboard_control_with_temporary_disable(
        control_id(set),
        action.clone(),
        state.syncing && current(state, set),
        button(text(format!("Direction: {}\nReview a change", label(set.mode))).size(13))
            .width(Length::Fill)
            .style(button::secondary)
            .on_press_maybe(action),
    )
}

pub(super) fn cancel_current(state: &mut State) -> Task<Message> {
    let Some(ticket) = state.direction.review.as_ref().map(|review| review.ticket) else {
        return Task::none();
    };
    update(state, DirectionMessage::Cancel(ticket))
}

pub(super) fn update(state: &mut State, message: DirectionMessage) -> Task<Message> {
    match message {
        DirectionMessage::Open(expected) => {
            if state.busy
                || active(state)
                || sharing::active(state)
                || pending::active(state)
                || state.creating
                || state.account_review.is_some()
                || !current(state, &expected)
            {
                return Task::none();
            }
            state.direction.sequence = state.direction.sequence.wrapping_add(1);
            let ticket = state.direction.sequence;
            let account = expected
                .account_id
                .clone()
                .expect("current confirmed folder");
            state.direction.review = Some(Review {
                ticket,
                chosen: expected.mode,
                expected,
                provider: None,
                phase: Phase::Reading,
                error: None,
                outcome: None,
            });
            state.busy = true;
            state.operation_label = Some("Checking folder direction".into());
            let (task, abort) = Task::perform(
                async move {
                    let client = Client::connect(centeralsync_core::APP_ID)
                        .await
                        .map_err(|error| error.to_string())?
                        .pin_provider_generation()
                        .await
                        .map_err(|error| error.to_string())?;
                    let (public_key, _) =
                        client.identity().await.map_err(|error| error.to_string())?;
                    if public_key != account {
                        return Err(
                            "The account changed. Close and review this folder again.".into()
                        );
                    }
                    Ok(ProviderPin(Arc::new(client)))
                },
                move |result| Message::Direction(DirectionMessage::Prepared(ticket, result)),
            )
            .abortable();
            state.direction.reading = Some(abort.abort_on_drop());
            Task::batch([
                keyboard::focus(format!("sync-direction-cancel:{ticket}")),
                task,
            ])
        }
        DirectionMessage::Prepared(ticket, result) => {
            let Some(review) = state
                .direction
                .review
                .as_ref()
                .filter(|review| review.ticket == ticket && review.phase == Phase::Reading)
            else {
                return Task::none();
            };
            let still_current = current(state, &review.expected);
            let review = state
                .direction
                .review
                .as_mut()
                .expect("matching preparation");
            state.direction.reading = None;
            state.busy = false;
            state.operation_label = None;
            match result {
                Ok(provider) if still_current => {
                    review.provider = Some(provider);
                    review.phase = Phase::Ready;
                }
                Ok(_) => {
                    review.phase = Phase::Settled;
                    review.error = Some(
                        "The saved folder changed. Close and review the current folder again."
                            .into(),
                    );
                }
                Err(error) => {
                    review.phase = Phase::Settled;
                    review.error = Some(error);
                }
            }
            keyboard::focus(format!("sync-direction-cancel:{ticket}"))
        }
        DirectionMessage::Choose(ticket, mode) => {
            let Some(review) = state.direction.review.as_ref() else {
                return Task::none();
            };
            if state.busy
                || review.ticket != ticket
                || review.phase != Phase::Ready
                || !current(state, &review.expected)
            {
                return Task::none();
            }
            state
                .direction
                .review
                .as_mut()
                .expect("current review")
                .chosen = mode;
            Task::none()
        }
        DirectionMessage::Confirm(ticket) => {
            let Some(review) = state.direction.review.as_ref() else {
                return Task::none();
            };
            if state.busy
                || review.ticket != ticket
                || review.phase != Phase::Ready
                || review.chosen == review.expected.mode
                || !current(state, &review.expected)
            {
                return Task::none();
            }
            let review = state.direction.review.as_mut().expect("current review");
            let Some(provider) = review.provider.take() else {
                return Task::none();
            };
            let expected = review.expected.clone();
            let chosen = review.chosen;
            review.phase = Phase::Saving;
            state.busy = true;
            state.operation_label = Some("Saving folder direction".into());
            Task::perform(
                async move {
                    let result = async {
                        let mut engine =
                            SyncEngine::open_default().map_err(|error| error.to_string())?;
                        engine
                            .set_mode_expected_with_provider(&expected, chosen, &provider.0)
                            .await
                            .map_err(|error| error.to_string())
                    }
                    .await;
                    Completion {
                        result,
                        loaded: load().await,
                    }
                },
                move |result| Message::Direction(DirectionMessage::Completed(ticket, result)),
            )
        }
        DirectionMessage::Completed(ticket, completion) => {
            if !state
                .direction
                .review
                .as_ref()
                .is_some_and(|review| review.ticket == ticket && review.phase == Phase::Saving)
            {
                return Task::none();
            }
            state.busy = false;
            state.operation_label = None;
            let succeeded = completion.result.is_ok();
            let result_text = match &completion.result {
                Ok(set) => format!(
                    "Direction saved: {}. Files and sharing grants were not changed by this action.",
                    label(set.mode)
                ),
                Err(error) => format!(
                    "{error}\nThe result may be uncertain. Close and refresh the folder before reviewing another change."
                ),
            };
            let refresh_error = match completion.loaded {
                Ok(loaded) => {
                    apply_loaded(state, loaded);
                    None
                }
                Err(error) => {
                    if let Ok(set) = completion.result
                        && let Some(existing) =
                            state.sets.iter_mut().find(|existing| existing.id == set.id)
                    {
                        *existing = set;
                    }
                    state.online = false;
                    state.account_id = None;
                    state.groups.clear();
                    state.available.clear();
                    Some(error)
                }
            };
            let review = state
                .direction
                .review
                .as_mut()
                .expect("admitted review retained");
            review.phase = Phase::Settled;
            if succeeded {
                review.outcome = Some(result_text);
            } else {
                review.error = Some(result_text);
            }
            if let Some(error) = refresh_error {
                let warning =
                    format!("Refresh failed: {error}. Close and refresh before continuing.");
                review.error = Some(match review.error.take() {
                    Some(prior) => format!("{prior}\n{warning}"),
                    None => warning,
                });
            }
            if succeeded {
                state.direction.completed_close = state.direction.deferred_close.take();
            } else {
                state.direction.deferred_close = None;
            }
            keyboard::focus(format!("sync-direction-cancel:{ticket}"))
        }
        DirectionMessage::Cancel(ticket) => {
            let Some(review) = state.direction.review.as_ref() else {
                return Task::none();
            };
            if review.ticket != ticket || review.phase == Phase::Saving {
                return Task::none();
            }
            let expected = review.expected.clone();
            let reading = review.phase == Phase::Reading;
            state.direction.review = None;
            if let Some(abort) = state.direction.reading.take() {
                abort.abort();
            }
            if reading {
                state.busy = false;
                state.operation_label = None;
            }
            if current(state, &expected) {
                keyboard::focus(control_id(&expected))
            } else {
                focus_selected_folder(state)
            }
        }
    }
}

pub(super) fn defer_close(state: &mut State, window: iced::window::Id) -> bool {
    if state
        .direction
        .review
        .as_ref()
        .is_some_and(|review| review.phase == Phase::Saving)
    {
        state.direction.deferred_close = Some(window);
        true
    } else {
        false
    }
}
pub(super) fn take_completed_close(state: &mut State) -> Option<iced::window::Id> {
    state.direction.completed_close.take()
}

#[cfg(test)]
pub(super) fn admitted_close_fixture(fails: bool) -> (State, Message) {
    tests::admitted_close_fixture(fails)
}

pub(super) fn label(mode: SyncMode) -> &'static str {
    match mode {
        SyncMode::SendReceive => "Send and receive",
        SyncMode::SendOnly => "Send only",
        SyncMode::ReceiveOnly => "Receive only",
    }
}
fn explanation(mode: SyncMode) -> &'static str {
    match mode {
        SyncMode::SendReceive => {
            "Send local changes and apply remote changes. Conflicting file changes are preserved for review."
        }
        SyncMode::SendOnly => {
            "Send local changes without applying remote changes to this folder. Conflicting remote revisions can pause syncing for review."
        }
        SyncMode::ReceiveOnly => {
            "Apply remote changes without sending local changes. Local edits are kept and reported for review instead of silently overwritten."
        }
    }
}
const COMPATIBILITY: &str = "Send only and Receive only upgrade the saved folder configuration format. Older CenteralSync versions cannot open any folders in this shared configuration until updated. Switching back to Send and receive does not downgrade it.";

pub(super) fn draft_choices(state: &State) -> Element<'_, Message> {
    let mut body = column![text("Direction").size(16)]
        .spacing(8)
        .width(Length::Fill);
    let modes: &[SyncMode] = if state.pending_attach.is_some() {
        &[
            SyncMode::SendReceive,
            SyncMode::SendOnly,
            SyncMode::ReceiveOnly,
        ]
    } else {
        &[SyncMode::SendReceive, SyncMode::SendOnly]
    };
    for &mode in modes {
        let action = state
            .form_operation
            .is_none()
            .then_some(Message::DraftMode(state.form_generation, mode));
        body = body.push(keyboard::keyboard_control(
            format!("sync-draft-mode:{}:{mode:?}", state.form_generation),
            action.clone(),
            button(
                text(format!(
                    "{}{}",
                    if state.draft_mode == mode {
                        "Selected: "
                    } else {
                        ""
                    },
                    label(mode)
                ))
                .size(13),
            )
            .width(Length::Fill)
            .style(button::secondary)
            .on_press_maybe(action),
        ));
    }
    body = body.push(
        text(explanation(state.draft_mode))
            .size(12)
            .wrapping(text::Wrapping::WordOrGlyph),
    );
    if state.draft_mode != SyncMode::SendReceive {
        body = body.push(
            text(COMPATIBILITY)
                .size(12)
                .wrapping(text::Wrapping::WordOrGlyph),
        );
    }
    body.into()
}

pub(super) fn view(state: &State) -> Element<'_, Message> {
    let review = state
        .direction
        .review
        .as_ref()
        .expect("direction review mounted");
    let mut body = column![
        text("Review folder direction").size(24),
        text(format!(
            "Folder: {}\nSpace ID: {}\nAccount: {}",
            review.expected.local_root.display(),
            review.expected.id,
            review
                .expected
                .account_id
                .as_deref()
                .unwrap_or("Unconfirmed")
        ))
        .wrapping(text::Wrapping::Glyph),
        text(format!(
            "Current direction: {}",
            label(review.expected.mode)
        ))
        .size(14),
    ]
    .spacing(12)
    .width(Length::Fill);
    for mode in [
        SyncMode::SendReceive,
        SyncMode::SendOnly,
        SyncMode::ReceiveOnly,
    ] {
        let action =
            (!state.busy && review.phase == Phase::Ready && current(state, &review.expected))
                .then_some(Message::Direction(DirectionMessage::Choose(
                    review.ticket,
                    mode,
                )));
        body = body.push(keyboard::keyboard_control(
            format!("sync-direction-choice:{}:{mode:?}", review.ticket),
            action.clone(),
            button(
                text(format!(
                    "{}{}",
                    if review.chosen == mode {
                        "Selected: "
                    } else {
                        ""
                    },
                    label(mode)
                ))
                .size(14),
            )
            .width(Length::Fill)
            .style(button::secondary)
            .on_press_maybe(action),
        ));
    }
    body = body.push(
        text(explanation(review.chosen))
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph),
    );
    body = body.push(
        text(COMPATIBILITY)
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph),
    );
    body = body.push(text("This changes local sync policy, not sharing permissions. Enabled folders resume ordinary syncing with this direction after the review closes.").size(13));
    if let Some(outcome) = &review.outcome {
        body = body.push(text(outcome).wrapping(text::Wrapping::WordOrGlyph));
    }
    if let Some(error) = &review.error {
        body = body.push(
            text(error)
                .color(theme(state).palette().danger)
                .wrapping(text::Wrapping::WordOrGlyph),
        );
    }
    let status = match review.phase {
        Phase::Reading => "Checking the current account...",
        Phase::Saving if state.direction.deferred_close.is_some() => {
            "Waiting for the saved direction before closing..."
        }
        Phase::Saving => "Saving direction...",
        _ => "",
    };
    body = body.push(text(status).size(13));
    let cancel = (review.phase != Phase::Saving)
        .then_some(Message::Direction(DirectionMessage::Cancel(review.ticket)));
    let confirm = (!state.busy
        && review.phase == Phase::Ready
        && review.provider.is_some()
        && review.chosen != review.expected.mode
        && current(state, &review.expected))
    .then_some(Message::Direction(DirectionMessage::Confirm(review.ticket)));
    let controls = column![
        keyboard::keyboard_control(
            format!("sync-direction-cancel:{}", review.ticket),
            cancel.clone(),
            button(if review.phase == Phase::Settled {
                "Close review"
            } else {
                "Cancel"
            })
            .width(Length::Fill)
            .style(button::secondary)
            .on_press_maybe(cancel)
        ),
        keyboard::keyboard_control(
            format!("sync-direction-confirm:{}", review.ticket),
            confirm.clone(),
            button("Save this direction")
                .width(Length::Fill)
                .style(primary_button_style)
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
                    .id("sync-direction-details")
                    .height(Length::Fill),
                controls
            ]
            .spacing(12)
            .height(Length::Fill)
            .width(Length::Fill),
        )
        .padding(20)
        .style(raised_surface)
        .height(Length::Fill)
        .width(Length::Fill),
    )
}
