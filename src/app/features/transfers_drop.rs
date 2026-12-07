//! Winit reports paths per window, without a pointer position or an end-of-drop event.
//! Only an explicitly selected Send workspace may collect them. Review seals the list.
use super::*;
use iced::window::{self, raw_window_handle::RawWindowHandle};
use std::{
    collections::HashSet,
    hash::{BuildHasher, RandomState},
};

#[derive(Clone, Debug)]
pub enum Event {
    Probe(window::Id),
    Backend(window::Id, bool),
    Input {
        window: window::Id,
        scope: u64,
        input: Input,
    },
    Validated {
        scope: u64,
        selection: u64,
        valid: bool,
    },
}

#[derive(Clone, Debug)]
pub enum Input {
    Hover(u64),
    Leave,
    Drop(PathBuf),
}

struct Batch {
    id: u64,
    recipient: Recipient,
    paths: Vec<PathBuf>,
    checking: bool,
    invalid: bool,
}

#[derive(Default, PartialEq)]
enum RetiredDrag {
    #[default]
    None,
    AwaitingDrop,
    Rejected,
}

#[derive(Default)]
pub(super) struct Workspace {
    window: Option<(window::Id, bool)>,
    scope: u64,
    exhausted: bool,
    target: Option<(u64, Recipient)>,
    // The backend can repeat hover events for the same item. Only this workspace keeps fingerprints.
    hover: HashSet<u64>,
    retired_drag: RetiredDrag,
    hover_key: RandomState,
    batch: Option<Batch>,
}

impl Workspace {
    fn retire(&mut self) {
        match self.scope.checked_add(1) {
            Some(scope) => self.scope = scope,
            None => self.exhausted = true,
        }
        self.target = None;
        if !self.hover.is_empty() {
            self.hover.clear();
            self.retired_drag = RetiredDrag::AwaitingDrop;
        }
        if let Some(batch) = &mut self.batch {
            batch.checking = false;
        }
    }

    pub(super) fn clear_account(&mut self) {
        self.discard();
    }

    pub(super) fn discard(&mut self) {
        self.retire();
        self.batch = None;
    }

    pub(super) fn can_discard(&self, selection: u64, scope: u64) -> bool {
        self.scope == scope && self.admission().is_some_and(|(id, _)| id == selection)
    }

    pub(super) fn admission(&self) -> Option<(u64, bool)> {
        self.batch.as_ref().map(|batch| (batch.id, batch.checking))
    }
}

pub fn reconcile_drop_workspace(state: &mut State, context: Option<&Context>) {
    if state.drop_files.exhausted {
        return;
    }
    let recipient = state.recipient.as_ref().filter(|recipient| {
        state
            .drop_files
            .window
            .is_some_and(|(_, supported)| supported)
            && context.is_some_and(|context| navigation_context_current(state, context))
            && state.ready()
            && !state.recipient_menu
            && !state.snapshot.recipients_loading
            && state.send_selection.is_none()
            && semantic_adapter::selected_send_recipient(state, recipient).is_some()
            && state
                .drop_files
                .batch
                .as_ref()
                .is_none_or(|batch| batch.recipient.target == recipient.target)
    });
    let target = recipient.map(|recipient| (state.epoch, recipient.clone()));
    if target != state.drop_files.target {
        state.drop_files.retire();
        if !state.drop_files.exhausted {
            state.drop_files.target = target;
        }
    }
}

pub fn inspect_drop_window() -> Task<Message> {
    window::oldest().and_then(|id| Task::done(Message::FileDrop(Event::Probe(id))))
}

// This application's single main window delivers every item through its widget event batch.
// In particular, a multi-file drop never competes for a bounded subscription queue.
pub fn window_drop_message(state: &State, event: &window::Event) -> Option<Message> {
    if state.drop_files.exhausted {
        return None;
    }
    let (window, true) = state.drop_files.window? else {
        return None;
    };
    let input = match event {
        window::Event::FileHovered(path) => Input::Hover(state.drop_files.hover_key.hash_one(path)),
        window::Event::FilesHoveredLeft => Input::Leave,
        window::Event::FileDropped(path) => Input::Drop(path.clone()),
        _ => return None,
    };
    Some(Message::FileDrop(Event::Input {
        window,
        scope: state.drop_files.scope,
        input,
    }))
}

#[cfg(test)]
pub(crate) fn project_drop_backend(state: &mut State, id: window::Id, supported: bool) {
    drop(super::update(state, Message::FileDrop(Event::Probe(id))));
    drop(super::update(
        state,
        Message::FileDrop(Event::Backend(id, supported)),
    ));
}

pub(super) fn update(state: &mut State, event: Event) -> Task<Message> {
    if state.drop_files.exhausted {
        return Task::none();
    }
    match event {
        Event::Probe(id) if state.drop_files.window.is_none() => {
            state.drop_files.window = Some((id, false));
            return window::run(id, move |native| {
                let supported = native.window_handle().is_ok_and(|handle| {
                    matches!(
                        handle.as_raw(),
                        RawWindowHandle::Xlib(_)
                            | RawWindowHandle::Xcb(_)
                            | RawWindowHandle::Win32(_)
                            | RawWindowHandle::AppKit(_)
                    )
                });
                Message::FileDrop(Event::Backend(id, supported))
            });
        }
        Event::Backend(id, supported) if state.drop_files.window == Some((id, false)) => {
            state.drop_files.window = Some((id, supported));
        }
        Event::Input {
            window,
            scope,
            input,
        } if state.drop_files.window == Some((window, true)) => match input {
            Input::Leave => {
                state.drop_files.hover.clear();
                state.drop_files.retired_drag = RetiredDrag::None;
            }
            // Native events in one widget batch are stamped before its navigation messages run.
            Input::Hover(_) if scope != state.drop_files.scope => {
                state.drop_files.retired_drag = RetiredDrag::AwaitingDrop;
            }
            Input::Hover(item) => {
                if state.drop_files.retired_drag != RetiredDrag::AwaitingDrop {
                    state.drop_files.retired_drag = RetiredDrag::None;
                    state.drop_files.hover.insert(item);
                }
            }
            Input::Drop(path) => {
                if state.drop_files.retired_drag != RetiredDrag::None {
                    // A file and its symlink can both arrive as the same canonical path on X11.
                    // Reject the entire retired gesture until Leave or the next originating hover.
                    state.drop_files.retired_drag = RetiredDrag::Rejected;
                    return Task::none();
                }
                if scope != state.drop_files.scope {
                    return Task::none();
                }
                state
                    .drop_files
                    .hover
                    .remove(&state.drop_files.hover_key.hash_one(&path));
                let Some((_, recipient)) = state.drop_files.target.clone() else {
                    return Task::none();
                };
                if state.send_selection.is_some()
                    || !state.ready()
                    || semantic_adapter::selected_send_recipient(state, &recipient).is_none()
                {
                    return Task::none();
                }
                if state
                    .drop_files
                    .batch
                    .as_ref()
                    .is_some_and(|batch| batch.checking || batch.paths.contains(&path))
                {
                    return Task::none();
                }
                let first = state.drop_files.batch.is_none();
                let Some(id) = state.next_id() else {
                    return Task::none();
                };
                let batch = state.drop_files.batch.get_or_insert_with(|| Batch {
                    id,
                    recipient,
                    paths: Vec::new(),
                    checking: false,
                    invalid: false,
                });
                batch.id = id;
                batch.paths.push(path);
                batch.invalid = false;
                if first {
                    return keyboard::focus_if_present(semantic_adapter::control_id(
                        state,
                        "review-dropped",
                    ));
                }
            }
        },
        Event::Validated {
            scope,
            selection,
            valid,
        } if scope == state.drop_files.scope
            && state.drop_files.target.is_some()
            && state.ready()
            && state.send_selection.is_none()
            && state.drop_files.admission() == Some((selection, true)) =>
        {
            if valid {
                let Some(batch) = state.drop_files.batch.take() else {
                    return Task::none();
                };
                return review_files(state, batch.id, batch.recipient, batch.paths);
            }
            let Some(batch) = state.drop_files.batch.as_mut() else {
                return Task::none();
            };
            batch.checking = false;
            batch.invalid = true;
        }
        _ => {}
    }
    Task::none()
}

pub(super) fn can_review(state: &State, selection: u64, scope: u64) -> bool {
    !state.drop_files.exhausted
        && state.drop_files.target.is_some()
        && state.drop_files.scope == scope
        && state.drop_files.admission() == Some((selection, false))
}

async fn regular_files(paths: &[PathBuf]) -> bool {
    for path in paths {
        if !path.is_absolute()
            || !tokio::fs::metadata(path)
                .await
                .is_ok_and(|metadata| metadata.is_file())
        {
            return false;
        }
    }
    !paths.is_empty()
}

#[cfg(test)]
#[test]
fn exhausted_drop_scope_rejects_old_validation_and_keeps_selection_discardable() {
    let recipient = Recipient {
        name: "Owned device".into(),
        target: centeral_sdk::protocol::Target::Device {
            device_id: "ab".repeat(32),
        },
    };
    let mut state = State::default();
    state.drop_files.scope = u64::MAX;
    state.drop_files.target = Some((1, recipient.clone()));
    state.drop_files.batch = Some(Batch {
        id: 5,
        recipient,
        paths: vec!["/owned/selection.txt".into()],
        checking: true,
        invalid: false,
    });
    state.drop_files.retire();
    assert_eq!(state.drop_files.scope, u64::MAX);
    assert!(state.drop_files.exhausted && state.drop_files.target.is_none());
    assert!(!can_review(&state, 5, u64::MAX));
    assert_eq!(
        update(
            &mut state,
            Event::Validated {
                scope: u64::MAX,
                selection: 5,
                valid: true,
            }
        )
        .units(),
        0
    );
    assert!(state.send_selection.is_none());
    assert!(state.drop_files.can_discard(5, u64::MAX));
    state.drop_files.discard();
    assert!(state.drop_files.batch.is_none() && state.drop_files.exhausted);
}

pub(super) fn review(state: &mut State, selection: u64) -> Task<Message> {
    let scope = state.drop_files.scope;
    if !can_review(state, selection, scope) {
        return Task::none();
    }
    let Some(batch) = state.drop_files.batch.as_mut() else {
        return Task::none();
    };
    batch.checking = true;
    let paths = batch.paths.clone();
    Task::perform(async move { regular_files(&paths).await }, move |valid| {
        Message::FileDrop(Event::Validated {
            scope,
            selection,
            valid,
        })
    })
}

pub(super) fn guidance(state: &State) -> Element<'_, Message> {
    let value = match &state.drop_files.target {
        Some((_, recipient)) => {
            let label = recipient_display_label(recipient, true);
            if state.drop_files.hover.is_empty() {
                format!("Choose files or drop them into this window to review for {label}.")
            } else {
                format!("Release to add files for {label}.")
            }
        }
        None => "Review your files here before sending an offer.".into(),
    };
    guidance_text(state, value)
}

pub(super) fn compact_guidance(state: &State) -> Option<Element<'_, Message>> {
    state.drop_files.target.as_ref()?;
    if state.drop_files.hover.is_empty() {
        Some(guidance_text(
            state,
            "Choose files or drop them here.".into(),
        ))
    } else {
        Some(guidance(state))
    }
}

fn guidance_text(state: &State, value: String) -> Element<'_, Message> {
    semantic_adapter::readable(
        state,
        "drop-guidance",
        value.clone(),
        false,
        text(value)
            .size(13)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph),
    )
}

pub(super) fn staged_view<'a>(
    state: &'a State,
    owner: &Accessibility,
) -> Option<Element<'a, Message>> {
    let batch = state.drop_files.batch.as_ref()?;
    let count = batch.paths.len();
    let label = if count == 1 {
        "1 dropped file".into()
    } else {
        format!("{count} dropped files")
    };
    let heading = format!(
        "{label} for {}",
        recipient_display_label(&batch.recipient, true)
    );
    let status = if batch.invalid {
        Some(
            "The selection includes a folder or unavailable file. Discard it and choose regular files.",
        )
    } else if batch.checking {
        Some("Checking dropped files…")
    } else if state.drop_files.target.is_none() {
        Some("Select the original recipient to review these files.")
    } else {
        None
    };
    let mut description = iced::widget::column![semantic_adapter::readable(
        state,
        "dropped-files-count",
        heading.clone(),
        false,
        text(heading)
            .size(15)
            .width(Length::Fill)
            .wrapping(text::Wrapping::WordOrGlyph)
    ),]
    .spacing(8);
    if let Some(status) = status {
        description = description.push(semantic_adapter::readable(
            state,
            "dropped-files-status",
            status.into(),
            true,
            text(status).size(13),
        ));
    } else if !state.drop_files.hover.is_empty() {
        description = description.push(guidance(state));
    }
    Some(
        iced::widget::column![
            description,
            row![
                control(
                    state,
                    owner,
                    "review-dropped",
                    "Review dropped files",
                    Some(Action::ReviewDroppedFiles {
                        selection: batch.id,
                        scope: state.drop_files.scope
                    }),
                    true
                ),
                control(
                    state,
                    owner,
                    "discard-dropped",
                    "Discard dropped files",
                    Some(Action::DiscardDroppedFiles {
                        selection: batch.id,
                        scope: state.drop_files.scope
                    }),
                    false
                ),
            ]
            .spacing(8)
            .wrap(),
        ]
        .spacing(8)
        .into(),
    )
}
