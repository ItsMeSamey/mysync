//! Delayed TextEditor selection: inspect the real mount, then mutate Content in its reducer.
#![forbid(unsafe_code)]
use super::{command, ssh_access::Scope};
use iced::Rectangle;
use iced::advanced::widget::{Id, Operation, operation::Outcome};
use iced_winit::accessibility::{ActionPermit, FieldSelection, OpaqueId};
use std::{any::Any, sync::Arc};

#[derive(Clone)]
pub struct SelectionTarget {
    pub scope: Scope,
    pub app_epoch: OpaqueId,
    pub identity: OpaqueId,
    pub occurrence: OpaqueId,
    pub expected: command::access::Snapshot,
    pub desired: FieldSelection,
}
impl std::fmt::Debug for SelectionTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SshSelectionTarget(<redacted>)")
    }
}

/// Ephemeral marker emitted by the actual command TextEditor wrapper in operate.
/// It is not an exported node and grants no mutable access to Content.
pub struct CurrentEditor {
    pub scope: Scope,
    pub app_epoch: OpaqueId,
    pub identity: OpaqueId,
    pub occurrence: OpaqueId,
    pub enabled: bool,
    pub snapshot: command::access::Snapshot,
}

pub type LiveEpoch = Arc<dyn Fn(OpaqueId) -> bool + Send + Sync>;
#[derive(Clone)]
pub struct SelectionReady {
    target: SelectionTarget,
    permit: ActionPermit,
    live: LiveEpoch,
}
impl std::fmt::Debug for SelectionReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SshSelectionReady(<redacted>)")
    }
}
impl SelectionReady {
    pub fn scope(&self) -> Scope {
        self.target.scope
    }
    /// Called only after the SSH reducer's current context/serial/view/privacy gates.
    pub fn apply(self, state: &mut command::State) -> bool {
        commit(
            state,
            &self.target,
            || (self.live)(self.target.app_epoch),
            || self.permit.consume(),
        )
    }
}

fn same_snapshot(a: &command::access::Snapshot, b: &command::access::Snapshot) -> bool {
    a.revision == b.revision
        && a.cursor == b.cursor
        && a.value == b.value
        && a.selection == b.selection
}
fn mounted(current: &CurrentEditor, target: &SelectionTarget) -> bool {
    current.enabled
        && current.scope == target.scope
        && current.app_epoch == target.app_epoch
        && current.identity == target.identity
        && current.occurrence == target.occurrence
        && same_snapshot(&current.snapshot, &target.expected)
}
fn commit(
    state: &mut command::State,
    target: &SelectionTarget,
    live: impl FnOnce() -> bool,
    consume: impl FnOnce() -> bool,
) -> bool {
    let Some(now) = command::access::snapshot(state) else {
        return false;
    };
    if !same_snapshot(&now, &target.expected) {
        return false;
    }
    command::access::select_current(
        state,
        target.expected.revision,
        target.expected.cursor,
        target.desired,
        live,
        consume,
    )
}

struct SelectCurrent {
    target: SelectionTarget,
    permit: ActionPermit,
    live: LiveEpoch,
    matches: usize,
}
impl Operation<SelectionReady> for SelectCurrent {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<SelectionReady>)) {
        visit(self);
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Any) {
        let Some(current) = state.downcast_ref::<CurrentEditor>() else {
            return;
        };
        if mounted(current, &self.target) && (self.live)(self.target.app_epoch) {
            self.matches = self.matches.saturating_add(1);
        }
    }
    fn finish(&self) -> Outcome<SelectionReady> {
        if self.matches != 1 || !(self.live)(self.target.app_epoch) {
            return Outcome::None;
        }
        // Clones share the original once-only permit. It is deliberately still unconsumed.
        Outcome::Some(SelectionReady {
            target: self.target.clone(),
            permit: self.permit.clone(),
            live: self.live.clone(),
        })
    }
}

/// Main app handles Target::Ssh(SelectDraft) without calling Accessibility::accept.
/// Map the typed result to Message::SshSelectionReady; do not wrap an arbitrary app Message.
pub fn task(
    target: SelectionTarget,
    permit: ActionPermit,
    live: LiveEpoch,
) -> iced::Task<SelectionReady> {
    if !live(target.app_epoch) {
        return iced::Task::none();
    }
    iced::advanced::widget::operate(SelectCurrent {
        target,
        permit,
        live,
        matches: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::widget::text_editor::{Action, Edit, Motion};
    use std::cell::Cell;
    fn paste(state: &mut command::State, text: &str) {
        command::update(
            state,
            command::Message::Edit(Action::Edit(Edit::Paste(Arc::new(text.into())))),
        )
        .unwrap();
    }
    fn target(state: &command::State) -> SelectionTarget {
        SelectionTarget {
            scope: Scope {
                serial: 4,
                epoch: 7,
                privacy_revision: 0,
            },
            app_epoch: OpaqueId::new(),
            identity: OpaqueId::new(),
            occurrence: OpaqueId::new(),
            expected: command::access::snapshot(state).unwrap(),
            desired: FieldSelection {
                anchor: 0,
                focus: 1,
            },
        }
    }
    #[test]
    fn actual_content_change_between_widget_and_reducer_rejects_without_consumption() {
        let mut state = command::State::default();
        paste(&mut state, "ab");
        let target = target(&state);
        let current = CurrentEditor {
            scope: target.scope,
            app_epoch: target.app_epoch,
            identity: target.identity,
            occurrence: target.occurrence,
            enabled: true,
            snapshot: target.expected.clone(),
        };
        assert!(mounted(&current, &target));
        paste(&mut state, "c");
        let consumes = Cell::new(0);
        assert!(!commit(
            &mut state,
            &target,
            || true,
            || {
                consumes.set(consumes.get() + 1);
                true
            }
        ));
        assert_eq!(consumes.get(), 0);
        assert_eq!(command::draft_text(&state), "abc");
    }
    #[test]
    fn cursor_change_and_dead_app_epoch_reject_before_consuming() {
        let mut state = command::State::default();
        paste(&mut state, "ab");
        let old = target(&state);
        command::update(
            &mut state,
            command::Message::Edit(Action::Move(Motion::Home)),
        )
        .unwrap();
        assert!(!commit(
            &mut state,
            &old,
            || true,
            || panic!("stale cursor consumed")
        ));
        let current = target(&state);
        assert!(!commit(
            &mut state,
            &current,
            || false,
            || panic!("dead epoch consumed")
        ));
    }
    #[test]
    fn current_selection_mutates_actual_content_only_after_once_boundary() {
        let mut state = command::State::default();
        paste(&mut state, "界b");
        let target = target(&state);
        let consumed = Cell::new(false);
        assert!(commit(
            &mut state,
            &target,
            || true,
            || !consumed.replace(true)
        ));
        assert_eq!(
            command::access::snapshot(&state)
                .unwrap()
                .selection
                .unwrap()
                .focus,
            1
        );
        assert_eq!(command::draft_text(&state), "界b");
        assert!(!commit(
            &mut state,
            &target,
            || true,
            || !consumed.replace(true)
        ));
    }
    #[test]
    fn remount_disabled_and_privacy_change_are_not_the_same_editor() {
        let mut state = command::State::default();
        paste(&mut state, "ab");
        let target = target(&state);
        let mut current = CurrentEditor {
            scope: target.scope,
            app_epoch: target.app_epoch,
            identity: target.identity,
            occurrence: target.occurrence,
            enabled: true,
            snapshot: target.expected.clone(),
        };
        assert!(mounted(&current, &target));
        current.occurrence = OpaqueId::new();
        assert!(!mounted(&current, &target));
        current.occurrence = target.occurrence;
        current.enabled = false;
        assert!(!mounted(&current, &target));
        current.enabled = true;
        current.scope.privacy_revision += 1;
        assert!(!mounted(&current, &target));
    }
}
