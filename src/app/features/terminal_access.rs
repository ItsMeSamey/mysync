//! Explicit viewport semantics for the existing terminal; never an editable value.
#![forbid(unsafe_code)]

use super::terminal::Terminal;
use alacritty_terminal::index::Side;
use iced_winit::accessibility::{DocumentAction, DocumentPosition, DocumentSide, DocumentViewport};

pub const MAX_DOCUMENT_BYTES: usize = 65_536;
const MAX_ROWS: usize = 120;
const MAX_COLUMNS: usize = 240;

#[path = "terminal_snapshot.rs"]
mod snapshot;
pub(crate) use snapshot::Snapshot;

/// Only explicit semantic operations materialize per-cell strings. Ordinary feed
/// uses reusable compact snapshots with exact comparison and no fingerprint.
pub fn viewport(terminal: &Terminal) -> DocumentViewport {
    let mut snapshot = Snapshot::default();
    snapshot.capture(terminal);
    snapshot.into_viewport()
}

pub fn exported_position(view: &DocumentViewport, position: &DocumentPosition) -> bool {
    view.lines.iter().any(|line| {
        line.row == position.row
            && line.cells.iter().any(|cell| {
                cell.column == position.column
                    && cell.column as usize + cell.width as usize <= view.columns as usize
            })
    })
}

fn side(value: DocumentSide) -> Side {
    match value {
        DocumentSide::Left => Side::Left,
        DocumentSide::Right => Side::Right,
    }
}

/// Caller first checks exact visible session/view epoch and current viewport revision.
/// No endpoint outside exported cells can select hidden scrollback or an omitted tail.
pub fn can_apply(terminal: &Terminal, expected_revision: u64, action: &DocumentAction) -> bool {
    if terminal.semantic_revision() != Some(expected_revision) {
        return false;
    }
    match action {
        DocumentAction::Select { anchor, focus } => {
            let current = viewport(terminal);
            exported_position(&current, anchor) && exported_position(&current, focus)
        }
        DocumentAction::Scroll(lines) => *lines != 0 && (-120..=120).contains(lines),
    }
}
pub fn apply(terminal: &mut Terminal, expected_revision: u64, action: DocumentAction) -> bool {
    if !can_apply(terminal, expected_revision, &action) {
        return false;
    }
    match action {
        DocumentAction::Select { anchor, focus } => {
            let current = viewport(terminal);
            if !exported_position(&current, &anchor) || !exported_position(&current, &focus) {
                return false;
            }
            terminal.begin_selection(anchor.row as i32, anchor.column as usize, side(anchor.side));
            terminal.update_selection(focus.row as i32, focus.column as usize, side(focus.side));
        }
        DocumentAction::Scroll(lines) => {
            if lines == 0 || !(-120..=120).contains(&lines) {
                return false;
            }
            terminal.scroll(lines);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    fn text(view: &DocumentViewport) -> String {
        view.lines
            .iter()
            .flat_map(|line| &line.cells)
            .map(|cell| cell.text.as_str())
            .collect()
    }
    #[test]
    fn actual_renderable_cells_hide_concealed_text_and_keep_unicode_width() {
        let mut terminal = Terminal::new(20, 2, 500);
        terminal.feed("A界e\u{301}\x1b[8mSECRET\x1b[0m".as_bytes());
        let view = viewport(&terminal);
        assert!(!text(&view).contains("SECRET"));
        assert!(
            view.lines[0]
                .cells
                .iter()
                .any(|cell| cell.text == "界" && cell.width == 2)
        );
        assert!(
            view.lines[0]
                .cells
                .iter()
                .any(|cell| cell.text == "e\u{301}")
        );
        assert!(!view.lines[0].cells.iter().any(|cell| cell.column == 2));
    }
    #[test]
    fn viewport_excludes_history_and_reports_scroll_position() {
        let mut terminal = Terminal::new(12, 2, 500);
        terminal.feed(b"old-secret\r\nline-two\r\nline-three");
        assert!(!text(&viewport(&terminal)).contains("old-secret"));
        terminal.scroll(1);
        assert!(viewport(&terminal).display_offset > 0);
    }
    #[test]
    fn output_and_scroll_revoke_queued_selection_without_remote_input() {
        let mut terminal = Terminal::new(12, 2, 500);
        terminal.feed(b"old\r\nline-two\r\nabc");
        let revision = terminal.semantic_revision().unwrap();
        terminal.feed(b"d");
        assert!(!apply(&mut terminal, revision, DocumentAction::Scroll(1)));
        let revision = terminal.semantic_revision().unwrap();
        assert!(apply(&mut terminal, revision, DocumentAction::Scroll(1)));
        assert!(!apply(&mut terminal, revision, DocumentAction::Scroll(1)));
        assert!(terminal.drain_responses().unwrap().is_empty());
    }
    #[test]
    fn selection_rejects_nonexported_spacer_and_outside_rows() {
        let mut terminal = Terminal::new(12, 2, 500);
        terminal.feed("界".as_bytes());
        let p = DocumentPosition {
            row: 0,
            column: 1,
            side: DocumentSide::Left,
        };
        let revision = terminal.semantic_revision().unwrap();
        assert!(!apply(
            &mut terminal,
            revision,
            DocumentAction::Select {
                anchor: p,
                focus: p
            }
        ));
        assert_eq!(terminal.semantic_revision(), Some(revision));
    }
    #[test]
    fn combining_output_is_bounded_and_reports_truncation() {
        let mut terminal = Terminal::new(240, 120, 0);
        let text = format!("a{}", "\u{301}".repeat(MAX_DOCUMENT_BYTES));
        terminal.feed(text.as_bytes());
        let view = viewport(&terminal);
        assert!(view.truncated);
        assert!(
            view.lines
                .iter()
                .flat_map(|line| &line.cells)
                .map(|cell| cell.text.len())
                .sum::<usize>()
                <= MAX_DOCUMENT_BYTES
        );
        assert_eq!((view.columns, view.rows), (240, 120));
    }
    #[test]
    fn actual_blank_rows_and_wide_wrap_preserve_exported_cell_geometry() {
        let mut terminal = Terminal::new(4, 3, 0);
        terminal.feed("abc界".as_bytes());
        let view = viewport(&terminal);
        assert_eq!((view.columns, view.rows), (4, 3));
        assert_eq!(view.lines.len(), 3);
        assert!(
            view.lines[2]
                .cells
                .iter()
                .all(|cell| cell.text == " " && cell.width == 1)
        );
        for line in &view.lines {
            let mut end = 0;
            for cell in &line.cells {
                assert_eq!(cell.column, end);
                end += u16::from(cell.width);
                assert!(end <= view.columns);
            }
        }
        assert!(
            view.lines[1]
                .cells
                .iter()
                .any(|cell| cell.text == "界" && cell.column == 0 && cell.width == 2)
        );
    }
    #[test]
    fn byte_limit_includes_bridge_row_separators_and_cursor_stays_exported() {
        let mut terminal = Terminal::new(240, 120, 0);
        terminal.feed(format!("a{}b", "\u{301}".repeat(32_760)).as_bytes());
        let view = viewport(&terminal);
        let total = view.lines.len()
            + view
                .lines
                .iter()
                .flat_map(|line| &line.cells)
                .map(|cell| cell.text.len())
                .sum::<usize>();
        assert!(total <= MAX_DOCUMENT_BYTES);
        assert!(view.truncated);
        assert!(
            view.cursor
                .as_ref()
                .is_none_or(|cursor| exported_position(&view, cursor))
        );
    }
    #[test]
    fn identical_output_and_idle_ticks_do_not_advance_semantic_revision() {
        let mut terminal = Terminal::new(12, 2, 0);
        terminal.feed(b"abc");
        let revision = terminal.semantic_revision();
        terminal.feed(b"");
        terminal.tick(std::time::Instant::now());
        assert_eq!(terminal.semantic_revision(), revision);
        terminal.feed(b"\rabc");
        assert_eq!(terminal.semantic_revision(), revision);
    }
}
