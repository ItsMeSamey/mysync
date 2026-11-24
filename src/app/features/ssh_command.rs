//! Local multiline input for an explicitly selected legacy command stream.
//! This module owns draft editing only. The session controller owns admission.
#![forbid(unsafe_code)]
#[path = "command_access.rs"]
pub(super) mod access;

use iced::widget::text_editor;
use iced::{Element, Length};
use std::fmt;

pub const MAX_INPUT_BYTES: usize = 64 * 1024;
const MAX_DRAFT_BYTES: usize = MAX_INPUT_BYTES - 1;

#[derive(Default)]
pub struct State {
    content: text_editor::Content,
    revision: u64,
    error: Option<String>,
}

impl fmt::Debug for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandDraft")
            .field("revision", &self.revision)
            .field("content", &"<redacted>")
            .field("error", &self.error)
            .finish()
    }
}

#[derive(Clone)]
pub enum Message {
    Edit(text_editor::Action),
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CommandEditorAction(<redacted>)")
    }
}

#[derive(Clone)]
pub struct PreparedInput {
    pub revision: u64,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for PreparedInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedCommandInput")
            .field("revision", &self.revision)
            .field("bytes", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    StaleRevision,
    EmptyDraft,
    DraftNotEmpty,
    TooLarge,
    RevisionExhausted,
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::StaleRevision => "The input changed. Review it before sending.",
            Self::EmptyDraft => "Enter input or choose Blank line.",
            Self::DraftNotEmpty => "Send or clear the draft before sending a blank line.",
            Self::TooLarge => "Input is limited to 64 KiB including its terminating newline.",
            Self::RevisionExhausted => "This editor cannot accept more input.",
        })
    }
}

impl std::error::Error for SubmitError {}

pub fn revision(state: &State) -> u64 {
    state.revision
}

pub fn is_empty(state: &State) -> bool {
    state.content.is_empty()
}

#[cfg(test)]
pub fn draft_text(state: &State) -> String {
    state.content.text()
}

pub fn error(state: &State) -> Option<&str> {
    state.error.as_deref()
}

/// Applies local editing without sending or persisting any command text.
pub fn update(state: &mut State, message: Message) -> Result<(), SubmitError> {
    let Message::Edit(action) = message;
    if !action.is_edit() {
        // Cursor movement, selection and scrolling never change send identity.
        state.content.perform(action);
        return Ok(());
    }
    if state.revision == u64::MAX {
        return reject_edit(state, SubmitError::RevisionExhausted);
    }
    if let text_editor::Action::Edit(text_editor::Edit::Paste(text)) = &action
        && text.len() > MAX_DRAFT_BYTES
    {
        // Reject a large clipboard without copying it into another editor.
        return reject_edit(state, SubmitError::TooLarge);
    }

    // Content::clone reconstructs text and loses its cursor/selection. Restore
    // BOTH endpoints before validating a replacement paste, indent or newline.
    let mut candidate = state.content.clone();
    candidate.move_to(state.content.cursor());
    candidate.perform(action.clone());
    if candidate.text().len() > MAX_DRAFT_BYTES {
        return reject_edit(state, SubmitError::TooLarge);
    }

    // Apply to the original editor exactly once: replacing it with the
    // candidate would discard its normal internal editing/scroll state.
    state.content.perform(action);
    state.revision += 1;
    state.error = None;
    Ok(())
}

fn reject_edit(state: &mut State, error: SubmitError) -> Result<(), SubmitError> {
    state.error = Some(error.to_string());
    Err(error)
}

fn check_revision(state: &State, expected: u64) -> Result<(), SubmitError> {
    if expected != state.revision {
        Err(SubmitError::StaleRevision)
    } else if state.revision == u64::MAX {
        // Never wrap a token back onto an old queued action.
        Err(SubmitError::RevisionExhausted)
    } else {
        Ok(())
    }
}

/// Returns normalized bytes without changing the draft. The caller must first
/// admit the bytes to its exact session's bounded queue, then accept_submission.
pub fn prepare_submit(state: &State, expected_revision: u64) -> Result<PreparedInput, SubmitError> {
    check_revision(state, expected_revision)?;
    if is_empty(state) {
        return Err(SubmitError::EmptyDraft);
    }
    let text = state.content.text();
    if text.len() > MAX_DRAFT_BYTES {
        return Err(SubmitError::TooLarge);
    }
    let mut bytes = normalize_newlines(&text);
    // Preserve intentional trailing blank lines, and do not add an extra blank
    // command when a pasted draft already has its terminating newline.
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(SubmitError::TooLarge);
    }
    Ok(PreparedInput {
        revision: expected_revision,
        bytes,
    })
}

/// A blank line is deliberate, and cannot erase an unrelated unsent draft.
pub fn prepare_blank_line(
    state: &State,
    expected_revision: u64,
) -> Result<PreparedInput, SubmitError> {
    check_revision(state, expected_revision)?;
    if !is_empty(state) {
        return Err(SubmitError::DraftNotEmpty);
    }
    Ok(PreparedInput {
        revision: expected_revision,
        bytes: vec![b'\n'],
    })
}

/// EOF has no local side effect and is available only after all draft text is
/// sent or deliberately cleared. Whitespace is still unsent input.
pub fn can_finish_input(state: &State, expected_revision: u64) -> bool {
    check_revision(state, expected_revision).is_ok() && is_empty(state)
}

/// Call only after queue admission succeeded. Rejection must leave this uncalled.
/// The revision also advances for an admitted blank line or EOF on an empty draft.
pub fn accept_submission(state: &mut State, expected_revision: u64) -> bool {
    if check_revision(state, expected_revision).is_err() {
        return false;
    }
    state.content = text_editor::Content::new();
    state.revision += 1;
    state.error = None;
    true
}

/// Explicit context/new-session reset. Disconnect alone must not call this:
/// retaining the native Content lets the user select and copy their draft.
pub fn reset(state: &mut State) {
    state.content = text_editor::Content::new();
    state.revision = state.revision.saturating_add(1);
    state.error = (state.revision == u64::MAX).then(|| SubmitError::RevisionExhausted.to_string());
}

fn normalize_newlines(text: &str) -> Vec<u8> {
    let mut output = Vec::with_capacity(text.len());
    let mut input = text.bytes().peekable();
    while let Some(byte) = input.next() {
        if byte == b'\r' {
            output.push(b'\n');
            if input.peek() == Some(&b'\n') {
                input.next();
            }
        } else {
            output.push(byte);
        }
    }
    output
}

/// A native editor, never wrapped in a composite keyboard button. The parent
/// keeps it enabled for local copy/edit after disconnect, while gating transport
/// controls separately. Iced's default Tab is ignored for shell focus traversal;
/// Enter edits a new line and never submits.
pub fn editor(
    state: &State,
    enabled: bool,
    id: impl Into<iced::advanced::widget::Id>,
) -> Element<'_, Message> {
    let editor = text_editor(&state.content)
        .id(id)
        .placeholder("Command or input")
        .font(iced::Font::MONOSPACE)
        .size(14)
        .padding(8)
        .height(Length::Fixed(72.0));
    if enabled {
        editor.on_action(Message::Edit).into()
    } else {
        editor.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn paste(state: &mut State, text: &str) -> Result<(), SubmitError> {
        update(
            state,
            Message::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(
                Arc::new(text.into()),
            ))),
        )
    }

    fn select_all(state: &mut State) {
        update(state, Message::Edit(text_editor::Action::SelectAll)).unwrap();
    }

    #[test]
    fn multiline_paste_retains_lines_and_normalizes_wire_endings() {
        let mut state = State::default();
        paste(&mut state, "first\r\nsecond\rthird").unwrap();
        let before = state.content.text();
        let prepared = prepare_submit(&state, revision(&state)).unwrap();
        assert_eq!(prepared.bytes, b"first\nsecond\nthird\n");
        assert_eq!(state.content.text(), before);
    }

    #[test]
    fn existing_terminator_and_intentional_trailing_blank_lines_are_preserved() {
        let mut state = State::default();
        paste(&mut state, "first\n\n").unwrap();
        assert_eq!(
            prepare_submit(&state, revision(&state)).unwrap().bytes,
            b"first\n\n"
        );
        assert_eq!(normalize_newlines("x\r\ny\rz\n"), b"x\ny\nz\n");
    }

    #[test]
    fn utf8_limit_reserves_the_final_newline_without_truncating_characters() {
        let mut state = State::default();
        let text = "€".repeat(MAX_DRAFT_BYTES / 3);
        assert_eq!(text.len(), MAX_DRAFT_BYTES);
        paste(&mut state, &text).unwrap();
        let prepared = prepare_submit(&state, revision(&state)).unwrap();
        assert_eq!(prepared.bytes.len(), MAX_INPUT_BYTES);
        assert_eq!(
            std::str::from_utf8(&prepared.bytes).unwrap(),
            format!("{text}\n")
        );
        let previous_revision = revision(&state);
        let previous_cursor = state.content.cursor();
        assert_eq!(
            update(
                &mut state,
                Message::Edit(text_editor::Action::Edit(text_editor::Edit::Insert('🦀')))
            ),
            Err(SubmitError::TooLarge),
        );
        assert_eq!(revision(&state), previous_revision);
        assert_eq!(state.content.cursor(), previous_cursor);
        assert_eq!(state.content.text(), text);
    }

    #[test]
    fn queue_rejection_leaves_draft_and_revision_until_explicit_acceptance() {
        let mut state = State::default();
        paste(&mut state, "first\nsecond").unwrap();
        let captured = revision(&state);
        let prepared = prepare_submit(&state, captured).unwrap();
        // A rejected queue leaves accept_submission uncalled.
        assert_eq!(state.content.text(), "first\nsecond");
        assert_eq!(revision(&state), captured);
        assert_eq!(
            prepare_submit(&state, captured).unwrap().bytes,
            prepared.bytes
        );
        assert!(accept_submission(&mut state, prepared.revision));
        assert!(is_empty(&state));
        assert_eq!(
            prepare_submit(&state, captured).unwrap_err(),
            SubmitError::StaleRevision
        );
    }

    #[test]
    fn duplicate_accept_cannot_clear_newer_input_or_selection() {
        let mut state = State::default();
        paste(&mut state, "first").unwrap();
        let captured = revision(&state);
        assert!(accept_submission(&mut state, captured));
        paste(&mut state, "newer").unwrap();
        select_all(&mut state);
        let cursor = state.content.cursor();
        let current_revision = revision(&state);
        assert!(!accept_submission(&mut state, captured));
        assert_eq!(state.content.text(), "newer");
        assert_eq!(state.content.cursor(), cursor);
        assert_eq!(revision(&state), current_revision);
    }

    #[test]
    fn blank_line_and_eof_are_explicit_empty_only_operations() {
        let mut state = State::default();
        let captured = revision(&state);
        assert_eq!(
            prepare_submit(&state, captured).unwrap_err(),
            SubmitError::EmptyDraft
        );
        assert!(can_finish_input(&state, captured));
        assert_eq!(prepare_blank_line(&state, captured).unwrap().bytes, b"\n");
        assert!(accept_submission(&mut state, captured));
        assert!(!can_finish_input(&state, captured));
        paste(&mut state, " \n").unwrap();
        let current = revision(&state);
        assert!(!can_finish_input(&state, current));
        assert_eq!(
            prepare_blank_line(&state, current).unwrap_err(),
            SubmitError::DraftNotEmpty
        );
        assert_eq!(state.content.text(), " \n");
    }

    #[test]
    fn reset_invalidates_old_actions_instead_of_resetting_the_counter() {
        let mut state = State::default();
        paste(&mut state, "unsent").unwrap();
        let captured = revision(&state);
        reset(&mut state);
        assert!(is_empty(&state));
        assert!(revision(&state) > captured);
        assert!(!accept_submission(&mut state, captured));
        assert!(!can_finish_input(&state, captured));
    }

    #[test]
    fn debug_output_redacts_drafts_pastes_and_prepared_bytes() {
        let secret = "private-command-value";
        let mut state = State::default();
        paste(&mut state, secret).unwrap();
        let message = Message::Edit(text_editor::Action::Edit(text_editor::Edit::Paste(
            Arc::new(secret.into()),
        )));
        let prepared = prepare_submit(&state, revision(&state)).unwrap();
        for debug in [
            format!("{state:?}"),
            format!("{message:?}"),
            format!("{prepared:?}"),
        ] {
            assert!(!debug.contains(secret));
            assert!(debug.contains("<redacted>"));
        }
    }

    #[test]
    fn selection_replacement_near_the_limit_uses_the_complete_selection() {
        let mut state = State::default();
        paste(&mut state, &"x".repeat(MAX_DRAFT_BYTES)).unwrap();
        let captured = revision(&state);
        select_all(&mut state);
        assert_eq!(revision(&state), captured);
        paste(&mut state, "replacement").unwrap();
        assert_eq!(state.content.text(), "replacement");
        assert_eq!(
            prepare_submit(&state, revision(&state)).unwrap().bytes,
            b"replacement\n"
        );
    }

    #[test]
    fn rejected_paste_preserves_selection_content_and_revision() {
        let mut state = State::default();
        paste(&mut state, "selected").unwrap();
        select_all(&mut state);
        let cursor = state.content.cursor();
        let selected = state.content.selection();
        let captured = revision(&state);
        assert_eq!(
            paste(&mut state, &"x".repeat(MAX_INPUT_BYTES)),
            Err(SubmitError::TooLarge)
        );
        assert_eq!(state.content.text(), "selected");
        assert_eq!(state.content.cursor(), cursor);
        assert_eq!(state.content.selection(), selected);
        assert_eq!(revision(&state), captured);
        assert!(error(&state).is_some());
    }

    #[test]
    fn enter_adds_a_line_without_preparing_or_accepting_a_submission() {
        let mut state = State::default();
        paste(&mut state, "first").unwrap();
        update(
            &mut state,
            Message::Edit(text_editor::Action::Edit(text_editor::Edit::Enter)),
        )
        .unwrap();
        paste(&mut state, "second").unwrap();
        assert_eq!(state.content.text(), "first\nsecond");
        assert_eq!(
            prepare_submit(&state, revision(&state)).unwrap().bytes,
            b"first\nsecond\n"
        );
    }

    #[test]
    fn revision_exhaustion_cannot_wrap_into_a_stale_send_token() {
        let mut state = State {
            revision: u64::MAX,
            ..State::default()
        };
        assert_eq!(
            prepare_blank_line(&state, u64::MAX).unwrap_err(),
            SubmitError::RevisionExhausted
        );
        assert!(!accept_submission(&mut state, u64::MAX));
        reset(&mut state);
        assert_eq!(revision(&state), u64::MAX);
        assert!(!can_finish_input(&state, u64::MAX));
    }
}
