//! Exact, reusable bounded semantic snapshot. No per-cell String allocation on feed.
use super::{MAX_COLUMNS, MAX_DOCUMENT_BYTES, MAX_ROWS, Terminal};
use alacritty_terminal::term::{TermMode, cell::Flags};
use alacritty_terminal::vte::ansi::CursorShape;
use iced_winit::accessibility::{
    DocumentCell, DocumentLine, DocumentPosition, DocumentSide, DocumentViewport,
};

#[derive(Clone, PartialEq, Eq)]
struct Cell {
    column: u16,
    width: u8,
    selected: bool,
    start: u32,
    end: u32,
}
#[derive(Clone, PartialEq, Eq)]
struct Line {
    row: u16,
    start: u32,
    end: u32,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Snapshot {
    columns: u16,
    rows: u16,
    display_offset: usize,
    mode: TermMode,
    lines: Vec<Line>,
    cells: Vec<Cell>,
    text: Vec<u8>,
    cursor: Option<DocumentPosition>,
    truncated: bool,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            columns: 0,
            rows: 0,
            display_offset: 0,
            mode: TermMode::empty(),
            lines: Vec::new(),
            cells: Vec::new(),
            text: Vec::new(),
            cursor: None,
            truncated: false,
        }
    }
}
impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TerminalSemanticSnapshot(<redacted>)")
    }
}
impl Snapshot {
    #[cfg(test)]
    pub(crate) fn storage(&self) -> [(usize, usize); 3] {
        [
            (self.text.as_ptr() as usize, self.text.capacity()),
            (self.cells.as_ptr() as usize, self.cells.capacity()),
            (self.lines.as_ptr() as usize, self.lines.capacity()),
        ]
    }
    /// Clear retains backing allocations. Each cell contributes fixed integers/flags;
    /// Unicode is encoded directly into one bounded reusable UTF-8 buffer.
    pub(crate) fn capture(&mut self, terminal: &Terminal) {
        let (columns, rows) = terminal.dimensions();
        self.columns = columns as u16;
        self.rows = rows as u16;
        self.mode = terminal.mode();
        self.lines.clear();
        self.cells.clear();
        self.text.clear();
        self.cursor = None;
        self.truncated = rows > MAX_ROWS || columns > MAX_COLUMNS;
        let content = terminal.renderable_content();
        self.display_offset = content.display_offset;
        let cursor = content.cursor;
        let selection = content.selection;
        for indexed in content.display_iter {
            let row = indexed.point.line.0 + self.display_offset as i32;
            let column = indexed.point.column.0;
            if row < 0 || row as usize >= rows {
                continue;
            }
            if row as usize >= MAX_ROWS || column >= MAX_COLUMNS {
                self.truncated = true;
                continue;
            }
            let cell = indexed.cell;
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let width = if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            let concealed = cell.flags.contains(Flags::HIDDEN);
            let required = if concealed {
                1
            } else {
                cell.zerowidth().map_or(cell.c.len_utf8(), |extra| {
                    extra.iter().fold(cell.c.len_utf8(), |sum, ch| {
                        sum.saturating_add(ch.len_utf8())
                    })
                })
            };
            let new_line = self.lines.last().is_none_or(|line| line.row != row as u16);
            let used = self.text.len() + self.lines.len();
            if required.saturating_add(usize::from(new_line))
                > MAX_DOCUMENT_BYTES.saturating_sub(used)
            {
                self.truncated = true;
                break;
            }
            if new_line {
                self.lines.push(Line {
                    row: row as u16,
                    start: self.cells.len() as u32,
                    end: self.cells.len() as u32,
                });
            }
            let start = self.text.len() as u32;
            if concealed {
                self.text.push(b' ');
            } else {
                let mut buffer = [0; 4];
                self.text
                    .extend_from_slice(cell.c.encode_utf8(&mut buffer).as_bytes());
                if let Some(extra) = cell.zerowidth() {
                    for ch in extra {
                        self.text
                            .extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
                    }
                }
            }
            self.cells.push(Cell {
                column: column as u16,
                width,
                start,
                end: self.text.len() as u32,
                selected: selection
                    .as_ref()
                    .is_some_and(|range| range.contains_cell(&indexed, cursor.point, cursor.shape)),
            });
            self.lines.last_mut().unwrap().end = self.cells.len() as u32;
        }
        let row = cursor.point.line.0 + self.display_offset as i32;
        if cursor.shape != CursorShape::Hidden && row >= 0 && (row as usize) < rows {
            let position = DocumentPosition {
                row: row as u16,
                column: cursor.point.column.0 as u16,
                side: DocumentSide::Left,
            };
            if self.lines.iter().any(|line| {
                line.row == position.row
                    && self.cells[line.start as usize..line.end as usize]
                        .iter()
                        .any(|cell| cell.column == position.column)
            }) {
                self.cursor = Some(position);
            }
        }
    }
    /// Per-cell strings are materialized only for an explicit semantic operation.
    pub(crate) fn into_viewport(self) -> DocumentViewport {
        let lines = self
            .lines
            .iter()
            .map(|line| DocumentLine {
                row: line.row,
                cells: self.cells[line.start as usize..line.end as usize]
                    .iter()
                    .map(|cell| DocumentCell {
                        column: cell.column,
                        width: cell.width,
                        selected: cell.selected,
                        text: std::str::from_utf8(
                            &self.text[cell.start as usize..cell.end as usize],
                        )
                        .expect("char encoder produces UTF-8")
                        .to_owned(),
                    })
                    .collect(),
            })
            .collect();
        DocumentViewport {
            columns: self.columns,
            rows: self.rows,
            display_offset: self.display_offset,
            lines,
            cursor: self.cursor,
            truncated: self.truncated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_actual_capture_reuses_flat_allocations_and_compares_exact_bytes() {
        let mut terminal = Terminal::new(240, 120, 0);
        terminal.feed("normal界e\u{301}".as_bytes());
        let mut a = Snapshot::default();
        a.capture(&terminal);
        let capacities = (a.text.capacity(), a.cells.capacity(), a.lines.capacity());
        let mut b = Snapshot::default();
        b.capture(&terminal);
        a.capture(&terminal);
        assert_eq!(
            (a.text.capacity(), a.cells.capacity(), a.lines.capacity()),
            capacities
        );
        assert!(a == b);
        terminal.feed(b"x");
        b.capture(&terminal);
        assert!(a != b); // Exact bytes/indices, not a collision-prone fingerprint.
    }
    #[test]
    fn compact_capture_and_document_materialization_preserve_blank_and_wide_cells() {
        let mut terminal = Terminal::new(4, 3, 0);
        terminal.feed("abc界".as_bytes());
        let mut snapshot = Snapshot::default();
        snapshot.capture(&terminal);
        assert!(snapshot.text.len() + snapshot.lines.len() <= MAX_DOCUMENT_BYTES);
        let view = snapshot.into_viewport();
        assert_eq!(view.lines.len(), 3);
        assert!(
            view.lines[1]
                .cells
                .iter()
                .any(|cell| cell.column == 0 && cell.width == 2 && cell.text == "界")
        );
        assert!(view.lines[2].cells.iter().all(|cell| cell.text == " "));
    }
}
