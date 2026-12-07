//! Explicit SSH targets. The main app's existing bounded broker owns delivery.
#![forbid(unsafe_code)]
use super::{
    Message, Page, State, command, command_input_matches, command_selection, command_view_matches,
    terminal_access,
};
use iced::widget::text_editor::Cursor;
use iced_winit::accessibility::{ActionPermit, DocumentAction, FieldAction, OpaqueId};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope {
    pub serial: u64,
    pub epoch: u64,
    pub privacy_revision: u64,
}
#[derive(Clone)]
pub enum Action {
    Document {
        revision: u64,
        action: DocumentAction,
    },
    ReplaceDraft {
        revision: u64,
        cursor: Cursor,
        value: String,
    },
    SelectDraft(command_selection::SelectionTarget),
    SendDraft {
        revision: u64,
    },
    BlankLine {
        revision: u64,
    },
    FinishInput {
        revision: u64,
    },
    SetAnnouncements {
        paused: bool,
    },
}
#[derive(Clone)]
pub struct Request {
    pub scope: Scope,
    pub action: Action,
}
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SshSemanticRequest(<redacted>)")
    }
}
impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SshSemanticAction(<redacted>)")
    }
}

/// Existing app broker supplies epoch, publisher and weak-broker liveness check.
/// No closure captures mutable feature state; this is not a second event queue.
#[derive(Clone)]
pub struct Access {
    pub epoch: OpaqueId,
    pub publish: Arc<dyn Fn(Request, ActionPermit) -> bool + Send + Sync>,
    pub live: command_selection::LiveEpoch,
}

pub fn scope(state: &State) -> Scope {
    Scope {
        serial: state.terminal_serial,
        epoch: state.view_epoch,
        privacy_revision: state.announcement_revision,
    }
}
fn current(state: &State, requested: Scope) -> bool {
    state.context.is_some()
        && state.visible
        && state.page == Page::Remote
        && scope(state) == requested
        && state.announcement_revision != u64::MAX
}

/// Main reducer must first check its current screen/tab/account/window/modal gates.
/// It must NOT preconsume ActionPermit using the generic Accessibility::accept path.
/// Selection is returned through a separate typed task; all other targets consume here.
pub fn dispatch(
    state: &mut State,
    request: Request,
    permit: ActionPermit,
    access: &Access,
) -> iced::Task<Message> {
    if !(access.live)(access.epoch) || !current(state, request.scope) {
        return iced::Task::none();
    }
    if let Action::SelectDraft(target) = request.action {
        if target.scope != request.scope
            || target.app_epoch != access.epoch
            || !command_view_matches(state, target.scope.serial, target.scope.epoch)
        {
            return iced::Task::none();
        }
        return command_selection::task(target, permit, access.live.clone())
            .map(Message::SemanticSelectionReady);
    }
    dispatch_immediate(
        state,
        request,
        || (access.live)(access.epoch),
        || permit.consume(),
    )
}

fn dispatch_immediate(
    state: &mut State,
    request: Request,
    live: impl FnOnce() -> bool,
    consume: impl FnOnce() -> bool,
) -> iced::Task<Message> {
    if !current(state, request.scope) {
        return iced::Task::none();
    }
    let Scope { serial, epoch, .. } = request.scope;
    let admissible = match &request.action {
        Action::Document { revision, action } => {
            terminal_access::can_apply(&state.terminal, *revision, action)
        }
        Action::ReplaceDraft {
            revision,
            cursor,
            value,
        } => {
            command_view_matches(state, serial, epoch)
                && command::access::can_apply(
                    &state.command,
                    *revision,
                    *cursor,
                    &FieldAction::SetValue(value.clone()),
                )
        }
        Action::SendDraft { revision } => {
            command_input_matches(state, serial, epoch, *revision)
                && command::prepare_submit(&state.command, *revision).is_ok()
        }
        Action::BlankLine { revision } => {
            command_input_matches(state, serial, epoch, *revision)
                && command::prepare_blank_line(&state.command, *revision).is_ok()
        }
        Action::FinishInput { revision } => {
            command_input_matches(state, serial, epoch, *revision)
                && command::can_finish_input(&state.command, *revision)
        }
        Action::SetAnnouncements { paused } => state.announcements_paused != *paused,
        Action::SelectDraft(_) => false,
    };
    if !admissible || !live() || !consume() {
        return iced::Task::none();
    }
    match request.action {
        Action::Document { revision, action } => {
            terminal_access::apply(&mut state.terminal, revision, action);
            iced::Task::none()
        }
        Action::ReplaceDraft {
            revision,
            cursor,
            value,
        } => {
            command::access::apply(
                &mut state.command,
                revision,
                cursor,
                FieldAction::SetValue(value),
            );
            iced::Task::none()
        }
        Action::SendDraft { revision } => {
            super::update(state, Message::SendCommand(serial, epoch, revision))
        }
        Action::BlankLine { revision } => {
            super::update(state, Message::SendBlankLine(serial, epoch, revision))
        }
        Action::FinishInput { revision } => {
            super::update(state, Message::FinishInput(serial, epoch, revision))
        }
        Action::SetAnnouncements { paused } => {
            set_announcements(state, request.scope, paused);
            iced::Task::none()
        }
        Action::SelectDraft(_) => iced::Task::none(),
    }
}

/// The ordinary local toggle uses this same reducer. It neither filters secrets nor alters PTY input.
pub fn set_announcements(state: &mut State, requested: Scope, paused: bool) {
    if current(state, requested) && state.announcements_paused != paused {
        state.announcements_paused = paused;
        state.announcement_revision = state.announcement_revision.saturating_add(1);
    }
}

/// Called from the typed Message variant after the app's current live gates again.
pub fn selection_ready(state: &mut State, ready: command_selection::SelectionReady) {
    let requested = ready.scope();
    if current(state, requested) && command_view_matches(state, requested.serial, requested.epoch) {
        ready.apply(&mut state.command);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absent_context_and_hidden_requests_never_consume() {
        let mut state = State::default();
        state.terminal.feed(b"visible");
        let revision = state.terminal.semantic_revision().unwrap();
        let request = Request {
            scope: scope(&state),
            action: Action::Document {
                revision,
                action: DocumentAction::Scroll(1),
            },
        };
        let _ = dispatch_immediate(
            &mut state,
            request.clone(),
            || true,
            || panic!("no context consumed"),
        );
        state.visible = false;
        let _ = dispatch_immediate(
            &mut state,
            request,
            || true,
            || panic!("hidden feature consumed"),
        );
        assert_eq!(state.terminal.semantic_revision(), Some(revision));
    }
    #[test]
    fn no_session_send_cannot_create_input_or_output_set_value() {
        let mut state = State::default();
        for action in [
            Action::SendDraft { revision: 0 },
            Action::BlankLine { revision: 0 },
            Action::FinishInput { revision: 0 },
        ] {
            let request = Request {
                scope: scope(&state),
                action,
            };
            let _ = dispatch_immediate(
                &mut state,
                request,
                || true,
                || panic!("absent session consumed"),
            );
        }
        assert!(state.session.is_none());
        assert!(state.terminal.drain_responses().unwrap().is_empty());
    }
    #[test]
    fn real_feature_scope_rejects_stale_session_view_and_privacy_before_consumption() {
        let mut state = super::super::render_fixture(super::super::RenderFixture::PtyOutput);
        let original = scope(&state);
        for changed in [
            Scope {
                serial: original.serial + 1,
                ..original
            },
            Scope {
                epoch: original.epoch + 1,
                ..original
            },
            Scope {
                privacy_revision: original.privacy_revision + 1,
                ..original
            },
        ] {
            let _ = dispatch_immediate(
                &mut state,
                Request {
                    scope: changed,
                    action: Action::SetAnnouncements { paused: false },
                },
                || true,
                || panic!("stale feature consumed"),
            );
        }
        assert!(state.announcements_paused);
    }
    #[test]
    fn current_local_toggle_consumes_once_without_session_or_terminal_input() {
        let mut state = super::super::render_fixture(super::super::RenderFixture::PtyOutput);
        let request = Request {
            scope: scope(&state),
            action: Action::SetAnnouncements { paused: false },
        };
        let consumes = std::cell::Cell::new(0);
        let _ = dispatch_immediate(
            &mut state,
            request.clone(),
            || true,
            || {
                consumes.set(consumes.get() + 1);
                true
            },
        );
        let _ = dispatch_immediate(
            &mut state,
            request,
            || true,
            || {
                consumes.set(consumes.get() + 1);
                true
            },
        );
        assert_eq!(consumes.get(), 1);
        assert!(!state.announcements_paused);
        assert!(state.session.is_none());
        assert!(state.terminal.drain_responses().unwrap().is_empty());
    }
}
