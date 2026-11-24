//! Explicit bounded terminal viewport semantics. Never exports all scrollback or
//! accepts raw keyboard bytes; input remains the application's ordinary focused path.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
/// A boundary on either side of a terminal cell, independent of its display width.
pub enum DocumentSide {
    /// The boundary immediately before the cell.
    Left,
    /// The boundary immediately after the cell.
    Right,
}
#[derive(Clone, Copy, PartialEq, Eq)]
/// An endpoint in the exposed terminal viewport, expressed in cell coordinates.
pub struct DocumentPosition {
    /// Zero-based viewport row containing the referenced cell.
    pub row: u16,
    /// Zero-based starting display column of the referenced cell.
    pub column: u16,
    /// Boundary before or after that cell; wide cells remain one text unit.
    pub side: DocumentSide,
}
#[derive(Clone, PartialEq, Eq)]
/// One deliberately exposed terminal cell and its current selection state.
pub struct DocumentCell {
    /// Zero-based starting display column; cells in a line must be contiguous.
    pub column: u16,
    /// Display width in terminal columns, either one or two.
    pub width: u8,
    /// Current visible UTF-8 cell text without line breaks. The caller must preserve
    /// hidden-cell redaction; the bridge does not identify secrets in ordinary output.
    pub text: String,
    /// Whether the application's current terminal selection includes this cell.
    pub selected: bool,
}
#[derive(Clone, PartialEq, Eq)]
/// An ordered row of cells in the bounded visible terminal excerpt.
pub struct DocumentLine {
    /// Zero-based viewport row; exposed rows must be unique and increasing.
    pub row: u16,
    /// Contiguous cells starting at column zero, in display order.
    pub cells: Vec<DocumentCell>,
}
#[derive(Clone, PartialEq, Eq)]
/// An explicitly supplied visible terminal excerpt, never the full scrollback.
/// Exposure is bounded to 120 rows, 240 columns, and 65,536 UTF-8 bytes including
/// joined line separators. Mark omitted visible content with `truncated`.
pub struct DocumentViewport {
    /// Actual viewport width in terminal columns, including columns omitted by a bound.
    pub columns: u16,
    /// Actual viewport height in rows, including rows omitted by a bound.
    pub rows: u16,
    /// Current terminal scrollback display offset, retained as snapshot context.
    pub display_offset: usize,
    /// Ordered visible lines selected by the application within the exposure bounds.
    pub lines: Vec<DocumentLine>,
    /// Current cursor endpoint, if it can be represented within the exposed cells.
    pub cursor: Option<DocumentPosition>,
    /// Whether the excerpt omits visible content; omitted text is not promised to be
    /// reachable through scrolling, and the accessible label states this limitation.
    pub truncated: bool,
}
#[derive(Clone, PartialEq, Eq)]
/// A local terminal-document request; it cannot inject keyboard bytes or replace output.
pub enum DocumentAction {
    /// Select a linear range using endpoints in the current exposed viewport.
    Select {
        /// Fixed endpoint of the requested selection.
        anchor: DocumentPosition,
        /// Moving endpoint of the requested selection.
        focus: DocumentPosition,
    },
    /// Scroll by terminal lines: positive moves up into history, negative moves down.
    /// The bridge maps ordinary scroll-up/down actions to three lines per request.
    Scroll(i32),
}
macro_rules! redacted_debug { ($($t:ty),*) => {$(impl fmt::Debug for $t {
    fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result {f.write_str(concat!(stringify!($t),"(..)"))}
})*}; }
redacted_debug!(
    DocumentSide,
    DocumentPosition,
    DocumentCell,
    DocumentLine,
    DocumentViewport,
    DocumentAction
);

/// Temporary explicit terminal-output description supplied during widget operation.
/// The application controls public-content exposure and must guard each action
/// against its current document revision and ordinary terminal admission.
pub struct SemanticDocument {
    /// Stable process-local identity of the annotated terminal document.
    pub identity: OpaqueId,
    /// Current mount or admission occurrence, rotated when its owning context changes.
    pub occurrence: OpaqueId,
    /// Explicit non-sensitive accessible name for the terminal output.
    pub label: String,
    /// Whether current application state permits local document interaction.
    pub enabled: bool,
    /// Current keyboard focus of the underlying terminal widget.
    pub focused: bool,
    /// Current bounded public viewport; no implicit text or scrollback is collected.
    pub viewport: DocumentViewport,
    /// Whether output changes are announced politely; false keeps live announcements off.
    pub announcements: bool,
    /// Temporary local action publisher. Its receiver must recheck current document
    /// state and consume the permit immediately before the ordinary selection or scroll.
    pub act: Option<Box<dyn FnOnce(DocumentAction, ActionPermit) -> bool + Send>>,
}

pub(super) const MAX_DOCUMENT_ROWS: usize = 120;
const MAX_DOCUMENT_COLUMNS: u16 = 240;
const MAX_DOCUMENT_BYTES: usize = 65536;

pub(super) fn valid_document(view: &DocumentViewport) -> bool {
    if view.rows == 0 || view.columns == 0 || view.lines.len() > MAX_DOCUMENT_ROWS {
        return false;
    }
    if (usize::from(view.rows) > MAX_DOCUMENT_ROWS || view.columns > MAX_DOCUMENT_COLUMNS)
        && !view.truncated
    {
        return false;
    }
    let mut bytes = 0usize;
    let mut prior_row = None;
    for line in &view.lines {
        if line.row >= view.rows
            || usize::from(line.row) >= MAX_DOCUMENT_ROWS
            || prior_row.is_some_and(|row| row >= line.row)
        {
            return false;
        }
        prior_row = Some(line.row);
        let mut end = 0u16;
        for cell in &line.cells {
            if !(1..=2).contains(&cell.width)
                || cell.column != end
                || cell.text.is_empty()
                || cell.text.chars().any(|c| c == '\n' || c == '\r')
            {
                return false;
            }
            let Some(next) = cell.column.checked_add(u16::from(cell.width)) else {
                return false;
            };
            if next > view.columns.min(MAX_DOCUMENT_COLUMNS) {
                return false;
            }
            end = next;
            bytes = bytes.saturating_add(cell.text.len());
        }
        bytes = bytes.saturating_add(1); // exact joined newline budget
        if bytes > MAX_DOCUMENT_BYTES {
            return false;
        }
    }
    view.cursor
        .is_none_or(|position| document_index(view, position).is_some())
}
fn row_text(line: &DocumentLine) -> String {
    line.cells.iter().map(|cell| cell.text.as_str()).collect()
}
fn row_lengths(line: &DocumentLine) -> Option<Vec<u8>> {
    line.cells
        .iter()
        .map(|cell| u8::try_from(cell.text.len()).ok().filter(|n| *n > 0))
        .collect()
}
fn document_index(view: &DocumentViewport, position: DocumentPosition) -> Option<(u16, usize)> {
    let line = view.lines.iter().find(|line| line.row == position.row)?;
    let index = line
        .cells
        .iter()
        .position(|cell| cell.column == position.column)?;
    Some((
        line.row,
        index + usize::from(position.side == DocumentSide::Right),
    ))
}
fn document_position(view: &DocumentViewport, row: u16, index: usize) -> Option<DocumentPosition> {
    let line = view.lines.iter().find(|line| line.row == row)?;
    let _ = row_lengths(line)?;
    if let Some(cell) = line.cells.get(index) {
        return Some(DocumentPosition {
            row,
            column: cell.column,
            side: DocumentSide::Left,
        });
    }
    if index == line.cells.len() {
        return line.cells.last().map(|cell| DocumentPosition {
            row,
            column: cell.column,
            side: DocumentSide::Right,
        });
    }
    None
}
fn native_position(
    view: &DocumentViewport,
    ids: &[NodeId],
    position: DocumentPosition,
) -> Option<accesskit::TextPosition> {
    let (row, index) = document_index(view, position)?;
    let line = view.lines.iter().find(|line| line.row == row)?;
    let _ = row_lengths(line)?;
    Some(accesskit::TextPosition {
        node: *ids.get(usize::from(row))?,
        character_index: index,
    })
}
pub(super) fn document_action(
    view: &DocumentViewport,
    ids: &[NodeId],
    action: Action,
    data: Option<&accesskit::ActionData>,
) -> Option<DocumentAction> {
    match (action, data) {
        (Action::ScrollUp, None) => Some(DocumentAction::Scroll(3)),
        (Action::ScrollDown, None) => Some(DocumentAction::Scroll(-3)),
        (Action::SetTextSelection, Some(accesskit::ActionData::SetTextSelection(selection))) => {
            let endpoint = |position: &accesskit::TextPosition| {
                let row = u16::try_from(ids.iter().position(|id| *id == position.node)?).ok()?;
                document_position(view, row, position.character_index)
            };
            Some(DocumentAction::Select {
                anchor: endpoint(&selection.anchor)?,
                focus: endpoint(&selection.focus)?,
            })
        }
        _ => None,
    }
}
pub(super) fn document_nodes(
    description: &Description,
    ids: &[NodeId],
) -> (Node, Vec<(NodeId, Node)>) {
    let SemanticKind::Document {
        viewport,
        announcements,
        has_handler,
    } = &description.kind
    else {
        unreachable!()
    };
    let mut node = Node::new(Role::Terminal);
    node.set_read_only(); // output document is never a SetValue/raw-input endpoint
    node.set_label(if viewport.truncated {format!("{}. Bounded visible viewport excerpt; some visible text is omitted and may not be reachable by scrolling",description.label)} else{description.label.clone()});
    node.set_value(
        viewport
            .lines
            .iter()
            .map(row_text)
            .collect::<Vec<_>>()
            .join("\n"),
    );
    node.set_live(if *announcements {
        accesskit::Live::Polite
    } else {
        accesskit::Live::Off
    });
    let mut children = Vec::new();
    let mut extras = Vec::new();
    for line in &viewport.lines {
        let id = ids[usize::from(line.row)];
        children.push(id);
        let mut text = Node::new(Role::TextRun);
        text.set_value(row_text(line));
        if let Some(lengths) = row_lengths(line) {
            text.set_character_lengths(lengths);
        }
        extras.push((id, text));
    }
    node.set_children(children);
    let selected: Vec<_> = viewport
        .lines
        .iter()
        .flat_map(|line| {
            line.cells
                .iter()
                .filter(|cell| cell.selected)
                .map(move |cell| (line.row, cell.column))
        })
        .collect();
    // A rectangular/disjoint terminal selection is not a linear text range.
    // Keep its text readable instead of publishing a misleading range.
    let mut phase = 0u8;
    let mut contiguous = true;
    for cell in viewport.lines.iter().flat_map(|line| line.cells.iter()) {
        if cell.selected {
            if phase == 2 {
                contiguous = false;
            }
            phase = 1;
        } else if phase == 1 {
            phase = 2;
        }
    }
    let selection = if contiguous
        && let (Some(&(ar, ac)), Some(&(fr, fc))) = (selected.first(), selected.last())
    {
        Some((
            DocumentPosition {
                row: ar,
                column: ac,
                side: DocumentSide::Left,
            },
            DocumentPosition {
                row: fr,
                column: fc,
                side: DocumentSide::Right,
            },
        ))
    } else if selected.is_empty() {
        viewport.cursor.map(|cursor| (cursor, cursor))
    } else {
        None
    };
    if let Some((anchor, focus)) = selection
        && let (Some(anchor), Some(focus)) = (
            native_position(viewport, ids, anchor),
            native_position(viewport, ids, focus),
        )
    {
        node.set_text_selection(accesskit::TextSelection { anchor, focus });
    }
    if description.enabled {
        node.add_action(Action::Focus);
        if description.visible && *has_handler {
            node.add_action(Action::ScrollUp);
            node.add_action(Action::ScrollDown);
            if viewport
                .lines
                .iter()
                .any(|line| !line.cells.is_empty() && row_lengths(line).is_some())
            {
                node.add_action(Action::SetTextSelection);
            }
        }
    }
    (node, extras)
}
