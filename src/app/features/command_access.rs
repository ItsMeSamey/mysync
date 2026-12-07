//! Included as a child of ssh_command; uses the actual native Content and reducer.
#![forbid(unsafe_code)]
use super::{MAX_DRAFT_BYTES, Message, State, update};
use iced::widget::text_editor::{self, Cursor, Position};
use iced_winit::accessibility::{FieldAction, FieldSelection, FieldValue};
use std::sync::Arc;

#[derive(Clone)]
pub struct Snapshot {
    pub value: FieldValue,
    pub selection: Option<FieldSelection>,
    pub revision: u64,
    pub cursor: Cursor,
}
impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CommandSnapshot(<redacted>)")
    }
}

/// TextRun units are Unicode scalars; native Content cursor columns are UTF-8 bytes.
/// Newline units map to the next line's column zero, never an arbitrary byte offset.
fn positions(state: &State) -> Option<(String, Vec<Position>, Vec<u8>)> {
    let mut value = String::new();
    let mut positions = vec![Position { line: 0, column: 0 }];
    let mut lengths = Vec::new();
    for (line_number, line) in state.content.lines().enumerate() {
        if line_number != 0 {
            value.push('\n');
            lengths.push(1);
            positions.push(Position {
                line: line_number,
                column: 0,
            });
        }
        for (byte, ch) in line.text.char_indices() {
            value.push(ch);
            lengths.push(ch.len_utf8() as u8);
            positions.push(Position {
                line: line_number,
                column: byte + ch.len_utf8(),
            });
        }
        if value.len() > MAX_DRAFT_BYTES {
            return None;
        }
    }
    Some((value, positions, lengths))
}

pub fn snapshot(state: &State) -> Option<Snapshot> {
    let (value, positions, lengths) = positions(state)?;
    let cursor = state.content.cursor();
    let focus = positions
        .iter()
        .position(|position| *position == cursor.position)?;
    let anchor = positions
        .iter()
        .position(|position| *position == cursor.selection.unwrap_or(cursor.position))?;
    Some(Snapshot {
        value: FieldValue::Text {
            value,
            character_lengths: Some(lengths),
        },
        selection: Some(FieldSelection { anchor, focus }),
        revision: state.revision,
        cursor,
    })
}

/// Pure final-reducer check. It does not consume admission or change Content.
pub fn can_apply(state: &State, revision: u64, cursor: Cursor, action: &FieldAction) -> bool {
    if state.revision != revision || state.revision == u64::MAX || state.content.cursor() != cursor
    {
        return false;
    }
    match action {
        FieldAction::SetValue(value) => value.len() <= MAX_DRAFT_BYTES,
        FieldAction::SetSelection(selection) => {
            positions(state).is_some_and(|(_, positions, _)| {
                selection.anchor < positions.len() && selection.focus < positions.len()
            })
        }
    }
}

/// Called only after current widget placement/permit and SSH serial/view gates.
/// Selection also binds the old cursor: local selection changes do not bump draft revision.
pub fn apply(state: &mut State, revision: u64, cursor: Cursor, action: FieldAction) -> bool {
    if !can_apply(state, revision, cursor, &action) {
        return false;
    }
    match action {
        FieldAction::SetValue(value) => {
            if value.len() > MAX_DRAFT_BYTES {
                return false;
            }
            // Validation precedes SelectAll. update owns the ordinary byte cap and revision.
            state.content.perform(text_editor::Action::SelectAll);
            update(
                state,
                Message::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(
                    Arc::new(value),
                ))),
            )
            .is_ok()
        }
        FieldAction::SetSelection(selection) => {
            select_current(state, revision, cursor, selection, || true, || true)
        }
    }
}

/// The delayed widget path reaches this only after exact expected-value/mount checks.
/// All mapping and current-caret validation precede the final original permit.
pub fn select_current(
    state: &mut State,
    revision: u64,
    cursor: Cursor,
    desired: FieldSelection,
    live: impl FnOnce() -> bool,
    consume: impl FnOnce() -> bool,
) -> bool {
    if !can_apply(state, revision, cursor, &FieldAction::SetSelection(desired)) {
        return false;
    }
    let Some((_, positions, _)) = positions(state) else {
        return false;
    };
    let Some(anchor) = positions.get(desired.anchor).copied() else {
        return false;
    };
    let Some(focus) = positions.get(desired.focus).copied() else {
        return false;
    };
    // Equal Some endpoints collapse an existing cosmic-text selection correctly.
    let next = Cursor {
        position: focus,
        selection: Some(anchor),
    };
    if !live() || !consume() {
        return false;
    }
    state.content.move_to(next);
    true
}

#[cfg(test)]
mod tests {
    use super::super::SubmitError;
    use super::*;
    fn paste(state: &mut State, value: &str) {
        update(
            state,
            Message::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(
                Arc::new(value.to_owned()),
            ))),
        )
        .unwrap();
    }
    #[test]
    fn actual_editor_unicode_and_multiline_positions_roundtrip() {
        let mut state = State::default();
        paste(&mut state, "a界e\u{301}\nz");
        let before = snapshot(&state).unwrap();
        assert!(apply(
            &mut state,
            before.revision,
            before.cursor,
            FieldAction::SetSelection(FieldSelection {
                anchor: 1,
                focus: 5
            })
        ));
        assert_eq!(
            state.content.cursor().selection,
            Some(Position { line: 0, column: 1 })
        );
        assert_eq!(
            state.content.cursor().position,
            Position { line: 1, column: 0 }
        );
        assert_eq!(state.revision, before.revision);
        let selected = snapshot(&state).unwrap().selection.unwrap();
        assert_eq!((selected.anchor, selected.focus), (1, 5));
    }
    #[test]
    fn set_value_is_local_and_send_remains_revision_bound() {
        let mut state = State::default();
        paste(&mut state, "old");
        let before = snapshot(&state).unwrap();
        assert!(apply(
            &mut state,
            before.revision,
            before.cursor,
            FieldAction::SetValue("printf ok".into())
        ));
        assert_eq!(
            super::super::prepare_submit(&state, before.revision).unwrap_err(),
            SubmitError::StaleRevision
        );
        let prepared = super::super::prepare_submit(&state, state.revision).unwrap();
        assert_eq!(prepared.bytes, b"printf ok\n");
        assert_eq!(state.content.text(), "printf ok");
        // No session or send callback exists in this editor path.
    }
    #[test]
    fn oversized_replace_and_stale_selection_preserve_actual_draft() {
        let mut state = State::default();
        paste(&mut state, "keep");
        let before = snapshot(&state).unwrap();
        assert!(!apply(
            &mut state,
            before.revision,
            before.cursor,
            FieldAction::SetValue("x".repeat(MAX_DRAFT_BYTES + 1))
        ));
        assert_eq!(state.content.text(), "keep");
        assert_eq!(state.content.cursor(), before.cursor);
        state
            .content
            .perform(text_editor::Action::Move(text_editor::Motion::Home));
        assert!(!apply(
            &mut state,
            before.revision,
            before.cursor,
            FieldAction::SetSelection(FieldSelection {
                anchor: 0,
                focus: 1
            })
        ));
    }
}
