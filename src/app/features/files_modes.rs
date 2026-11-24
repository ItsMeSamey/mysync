//! Local sync direction is separate from resource access and group grants.
use super::*;
use iced::widget::column;

pub(super) const COMPATIBILITY: &str = "Send only or Receive only upgrades this device's shared folder configuration. Older standalone CenteralSync versions cannot open any folders in that shared configuration until updated. Switching back does not undo that upgrade.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Review {
    pub id: u64,
    pub expected: SyncSet,
    pub context: Context,
    pub selected: SyncMode,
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
            "Publish local changes and apply remote changes. Conflicting file edits may need review."
        }
        SyncMode::SendOnly => {
            "Publish local changes; do not apply remote changes here. Conflicting remote changes pause this folder."
        }
        SyncMode::ReceiveOnly => {
            "Apply remote changes; do not publish local changes. Conflicting local edits pause this folder and are kept."
        }
    }
}

pub(super) fn draft_allowed(draft: &Draft, mode: SyncMode) -> bool {
    draft.attach.is_some() || mode != SyncMode::ReceiveOnly
}

pub(super) fn draft_select(state: &mut State, id: u64, mode: SyncMode) -> Task<Message> {
    if !draft_editable(state) {
        return Task::none();
    }
    if let Some(draft) = &mut state.draft
        && draft.review_id == id
        && draft_allowed(draft, mode)
    {
        draft.mode = mode;
        state.error = None;
    }
    Task::none()
}

pub(super) fn ask(state: &mut State, expected: SyncSet) -> Task<Message> {
    if !no_form(state)
        || state.pending.is_some()
        || owned_set(state, &expected.id) != Some(&expected)
    {
        return Task::none();
    }
    let Some(context) = state.context.clone() else {
        return Task::none();
    };
    state.sequence = state.sequence.wrapping_add(1);
    state.mode_review = Some(Review {
        id: state.sequence,
        selected: expected.mode,
        expected,
        context,
    });
    state.error = None;
    keyboard::focus_if_present(control_id(
        state,
        &format!("mode-cancel:{}", state.sequence),
    ))
}

pub(super) fn current(state: &State, id: u64, expected: &SyncSet) -> bool {
    state.pending.is_none()
        && state.mode_review.as_ref().is_some_and(|review| {
            review.id == id
                && &review.expected == expected
                && state.context.as_ref() == Some(&review.context)
                && owned_set(state, &expected.id) == Some(expected)
        })
}

pub(super) fn select(
    state: &mut State,
    id: u64,
    expected: SyncSet,
    mode: SyncMode,
) -> Task<Message> {
    if current(state, id, &expected)
        && let Some(review) = &mut state.mode_review
    {
        review.selected = mode;
        state.error = None;
    }
    Task::none()
}

pub(super) fn cancel(state: &mut State, id: u64, expected: SyncSet) -> Task<Message> {
    if state.pending.is_some()
        || !state.mode_review.as_ref().is_some_and(|review| {
            review.id == id
                && review.expected == expected
                && state.context.as_ref() == Some(&review.context)
        })
    {
        return Task::none();
    }
    state.mode_review = None;
    state.error = None;
    let origin = if owned_set(state, &expected.id).is_some() {
        format!("mode:{}", expected.id)
    } else if discovery_ready(state) {
        "add".into()
    } else {
        "refresh".into()
    };
    keyboard::focus_if_present(control_id(state, &origin))
}

pub(super) fn confirm(
    state: &mut State,
    id: u64,
    expected: SyncSet,
    mode: SyncMode,
) -> Task<Message> {
    if !current(state, id, &expected)
        || !state
            .mode_review
            .as_ref()
            .is_some_and(|review| review.selected == mode)
        || expected.mode == mode
    {
        return Task::none();
    }
    begin(
        state,
        "Changing sync direction",
        Operation::Mode(expected, mode),
    )
}

enum OptionsSource<'a> {
    Draft(&'a Draft),
    Review(&'a Review),
}

fn options<'a>(
    state: &'a State,
    owner: &Accessibility,
    source: OptionsSource<'_>,
) -> Element<'a, Message> {
    let selected = match &source {
        OptionsSource::Draft(draft) => draft.mode,
        OptionsSource::Review(review) => review.selected,
    };
    let mut body = column![text("Sync direction").size(15)].spacing(6);
    for (slug, mode) in [
        ("both", SyncMode::SendReceive),
        ("send", SyncMode::SendOnly),
        ("receive", SyncMode::ReceiveOnly),
    ] {
        if let OptionsSource::Draft(draft) = &source
            && !draft_allowed(draft, mode)
        {
            continue;
        }
        let description = if selected == mode {
            format!("{} (selected)", label(mode))
        } else {
            label(mode).into()
        };
        let (id, message, enabled) = match &source {
            OptionsSource::Draft(draft) => (
                format!("draft-mode:{slug}"),
                Message::DraftModeSelected(draft.review_id, mode),
                draft_editable(state) && draft_allowed(draft, mode),
            ),
            OptionsSource::Review(review) => (
                format!("mode-choice:{slug}"),
                Message::ModeSelected(review.id, review.expected.clone(), mode),
                current(state, review.id, &review.expected),
            ),
        };
        body = body.push(control(state, owner, &id, &description, enabled, message));
    }
    let detail = format!(
        "{} Direction does not change anyone's access rights or group grants. {}",
        explanation(selected),
        COMPATIBILITY
    );
    body = body.push(semantic_adapter::readable(
        state,
        "mode-explanation",
        detail.clone(),
        false,
        text(detail)
            .size(13)
            .wrapping(text::Wrapping::WordOrGlyph)
            .style(super::super::super::muted_text_style),
    ));
    body.into()
}

pub(super) fn draft_options<'a>(
    state: &'a State,
    owner: &Accessibility,
    draft: &'a Draft,
) -> Element<'a, Message> {
    options(state, owner, OptionsSource::Draft(draft))
}

pub(super) fn view<'a>(state: &'a State, owner: &Accessibility) -> Element<'a, Message> {
    let Some(review) = &state.mode_review else {
        return Space::new().height(0).into();
    };
    let description = format!(
        "Sync direction for {} at {}. Current direction {}. {}",
        review.expected.name,
        review.expected.local_root.display(),
        label(review.expected.mode),
        COMPATIBILITY
    );
    semantic_adapter::group(
        state,
        "mode-review-description",
        description,
        container(
            column![
                text(format!("Direction for {}", review.expected.name))
                    .size(18)
                    .wrapping(text::Wrapping::WordOrGlyph),
                text(review.expected.local_root.display().to_string())
                    .size(13)
                    .wrapping(text::Wrapping::WordOrGlyph),
                options(state, owner, OptionsSource::Review(review)),
            ]
            .spacing(10),
        )
        .padding(12)
        .width(Length::Fill)
        .style(super::super::super::elevated_surface_style),
    )
}

pub(super) fn actions<'a>(state: &'a State, owner: &Accessibility) -> Element<'a, Message> {
    let Some(review) = &state.mode_review else {
        return Space::new().height(0).into();
    };
    row![
        Space::new().width(Length::Fill),
        control(
            state,
            owner,
            &format!("mode-cancel:{}", review.id),
            "Cancel",
            true,
            Message::CancelMode(review.id, review.expected.clone())
        ),
        control(
            state,
            owner,
            &format!("mode-confirm:{}", review.id),
            "Apply direction",
            current(state, review.id, &review.expected) && review.expected.mode != review.selected,
            Message::ConfirmMode(review.id, review.expected.clone(), review.selected)
        ),
    ]
    .spacing(8)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direction_is_chosen_before_attachment_and_create_cannot_receive_only() {
        let mut state = super::super::render_fixture(RenderFixture::Draft);
        assert_eq!(
            update(
                &mut state,
                Message::DraftModeSelected(0, SyncMode::ReceiveOnly)
            )
            .units(),
            0
        );
        assert_eq!(state.draft.as_ref().unwrap().mode, SyncMode::SendReceive);
        assert_eq!(
            update(
                &mut state,
                Message::DraftModeSelected(0, SyncMode::SendOnly)
            )
            .units(),
            0
        );
        assert_eq!(state.draft.as_ref().unwrap().mode, SyncMode::SendOnly);
        state.draft.as_mut().unwrap().attach = Some(AvailableSet {
            can_write: None,
            id: "1".repeat(32),
            name: "Existing documents".into(),
            account_id: "a".repeat(64),
        });
        assert_eq!(
            update(
                &mut state,
                Message::DraftModeSelected(0, SyncMode::ReceiveOnly)
            )
            .units(),
            0
        );
        assert_eq!(state.draft.as_ref().unwrap().mode, SyncMode::ReceiveOnly);
        assert!(
            state.pending.is_none(),
            "direction selection does not start a sync"
        );
    }

    #[test]
    fn restored_draft_rejects_old_generation_direction_input() {
        let mut state = super::super::render_fixture(RenderFixture::Draft);
        let old_id = state.draft.as_ref().unwrap().review_id;
        let original = state.draft.as_ref().unwrap().clone();
        let mut replacement = state.context.as_ref().unwrap().clone();
        replacement.generation += 1;
        drop(suspend_context(&mut state));
        drop(set_context(&mut state, Some(replacement)));
        let restored = state.draft.as_ref().unwrap();
        assert_ne!(restored.review_id, old_id);
        assert_eq!(restored.name, original.name);
        assert_eq!(restored.folder, original.folder);
        assert_eq!(restored.groups, original.groups);
        assert_eq!(restored.mode, original.mode);
        assert_eq!(
            update(
                &mut state,
                Message::DraftModeSelected(old_id, SyncMode::SendOnly)
            )
            .units(),
            0
        );
        assert_eq!(state.draft.as_ref().unwrap().mode, original.mode);
        // The load task was never polled; retire its reducer ticket without IO.
        let ticket = state.pending.as_ref().unwrap().ticket.clone();
        assert_eq!(
            update(
                &mut state,
                Message::Completed(ticket, Err("owned unpolled fixture".into()))
            )
            .units(),
            0
        );
        assert!(state.pending.is_none());
    }

    #[test]
    fn reopened_direction_review_rejects_old_confirmation_and_selection() {
        let mut state = super::super::tests::ready();
        let expected = state.snapshot.as_ref().unwrap().sets[0].clone();
        drop(update(&mut state, Message::AskMode(expected.clone())));
        let old_id = state.mode_review.as_ref().unwrap().id;
        drop(update(
            &mut state,
            Message::ModeSelected(old_id, expected.clone(), SyncMode::SendOnly),
        ));
        drop(update(
            &mut state,
            Message::CancelMode(old_id, expected.clone()),
        ));
        drop(update(&mut state, Message::AskMode(expected.clone())));
        let current_id = state.mode_review.as_ref().unwrap().id;
        assert_ne!(old_id, current_id);
        assert_eq!(
            update(
                &mut state,
                Message::ModeSelected(old_id, expected.clone(), SyncMode::ReceiveOnly)
            )
            .units(),
            0
        );
        assert_eq!(
            state.mode_review.as_ref().unwrap().selected,
            SyncMode::SendReceive
        );
        assert_eq!(
            update(
                &mut state,
                Message::ConfirmMode(old_id, expected.clone(), SyncMode::SendOnly)
            )
            .units(),
            0
        );
        assert!(state.pending.is_none());
        drop(set_context(&mut state, None));
        assert_eq!(
            update(
                &mut state,
                Message::ConfirmMode(current_id, expected, SyncMode::SendOnly)
            )
            .units(),
            0
        );
        assert!(state.mode_review.is_none() && state.pending.is_none());
    }
}
