//! Synthetic parent-shell UI and lifecycle fixtures, compiled only in tests.
//!
//! This state owns no Session, process, socket, Provider, configuration path, or
//! resource cleanup. It exercises parent shutdown admission and the real cleanup
//! widgets only. Dropping its unpolled task is not evidence of a process or
//! runtime-task join.
#![cfg(test)]

use super::{Message, State};
use iced::Task;

pub(super) struct CleanupFixture {
    error: Option<String>,
    retry_count: usize,
    retry_pending: bool,
}

/// Build a nonquiescent synthetic cleanup state for parent-shell widget tests.
/// The first retry clears the displayed error and remains pending indefinitely.
pub fn cleanup_widget_fixture(error: &str) -> State {
    State {
        cleanup_fixture: Some(CleanupFixture {
            error: Some(error.to_owned()),
            retry_count: 0,
            retry_pending: false,
        }),
        ..State::default()
    }
}

/// Count admissions, not task polls or completed cleanup operations.
pub fn cleanup_fixture_retry_count(state: &State) -> usize {
    state
        .cleanup_fixture
        .as_ref()
        .map_or(0, |fixture| fixture.retry_count)
}

pub(super) fn has_cleanup_fixture(state: &State) -> bool {
    state.cleanup_fixture.is_some()
}

pub(super) fn cleanup_error(state: &State) -> Option<&str> {
    state.cleanup_fixture.as_ref()?.error.as_deref()
}

/// `Some` handles only synthetic fixture state; ordinary states use real cleanup.
pub(super) fn retry_cleanup_fixture(state: &mut State) -> Option<Task<Message>> {
    let fixture = state.cleanup_fixture.as_mut()?;
    if fixture.retry_pending {
        return Some(Task::none());
    }
    fixture.retry_pending = true;
    fixture.retry_count += 1;
    fixture.error = None;

    // One pollable, inert future: no fake completion message or ownership join.
    // The parent widget test intentionally drops this task without polling it.
    Some(Task::perform(
        std::future::pending::<Message>(),
        std::convert::identity,
    ))
}
