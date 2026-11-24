//! Prepared actual Terminal mutation checks; no timing threshold or allocator replacement.
use super::*;

fn storage(terminal: &Terminal) -> [[(usize, usize); 3]; 2] {
    let mut buffers = [
        terminal.semantic_view.storage(),
        terminal.semantic_next.storage(),
    ];
    buffers.sort();
    buffers
}
#[test]
fn repeated_same_capacity_output_changes_reuse_both_actual_revision_buffers() {
    let mut terminal = Terminal::new(240, 120, 0);
    terminal.feed(b"aaa");
    terminal.feed(b"\rbbb");
    let allocations = storage(&terminal);
    let mut revision = terminal.semantic_revision().unwrap();
    for bytes in [b"\rccc", b"\rddd", b"\reee", b"\rfff", b"\rggg"] {
        terminal.feed(bytes);
        assert_eq!(storage(&terminal), allocations);
        assert_eq!(terminal.semantic_revision(), Some(revision + 1));
        revision += 1;
    }
    terminal.feed(b"\rggg");
    assert_eq!(storage(&terminal), allocations);
    assert_eq!(terminal.semantic_revision(), Some(revision));
}
#[test]
fn nested_reset_preserves_storage_monotonic_revision_and_exhaustion() {
    let mut terminal = Terminal::new(12, 2, 0);
    terminal.feed(b"abc");
    terminal.feed(b"d");
    let allocations = storage(&terminal);
    let before = terminal.semantic_revision().unwrap();
    terminal.reset_command_stream(); // outer reset_command_stream + nested reset
    assert_eq!(terminal.semantic_revision(), Some(before + 1));
    assert_eq!(storage(&terminal), allocations);
    terminal.semantic_revision = Some(u64::MAX);
    terminal.feed(b"different");
    assert_eq!(terminal.semantic_revision(), None);
    terminal.reset();
    assert_eq!(terminal.semantic_revision(), None);
    terminal.reset_command_stream();
    assert_eq!(terminal.semantic_revision(), None);
}
#[test]
fn genuine_visible_change_rejects_old_selection_without_mutation() {
    use iced_winit::accessibility::{DocumentAction, DocumentPosition, DocumentSide};
    let mut terminal = Terminal::new(12, 2, 0);
    terminal.feed(b"abc");
    let revision = terminal.semantic_revision().unwrap();
    let anchor = DocumentPosition {
        row: 0,
        column: 0,
        side: DocumentSide::Left,
    };
    let focus = DocumentPosition {
        row: 0,
        column: 1,
        side: DocumentSide::Right,
    };
    terminal.feed(b"\rxyz");
    let now = super::super::terminal_access::viewport(&terminal);
    assert!(!super::super::terminal_access::apply(
        &mut terminal,
        revision,
        DocumentAction::Select { anchor, focus }
    ));
    assert!(super::super::terminal_access::viewport(&terminal) == now);
}
