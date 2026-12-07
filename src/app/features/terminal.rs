//! Embedded terminal state backed by Alacritty's parser and screen model.
use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::{Config, Osc52, RenderableContent, TermMode};
use alacritty_terminal::vte::ansi::{ClearMode, Color, Handler, Mode, NamedMode, Processor, Rgb};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const MAX_COLUMNS: usize = 240;
const MAX_ROWS: usize = 120;
const MAX_SCROLLBACK: usize = 500;
const MAX_REPLY_BYTES: usize = 65_536;
const MAX_REPLIES: usize = 64;

#[derive(Clone, Copy)]
struct Size {
    columns: usize,
    rows: usize,
}

impl Size {
    fn bounded(columns: usize, rows: usize) -> Self {
        Self {
            columns: columns.clamp(2, MAX_COLUMNS),
            rows: rows.clamp(1, MAX_ROWS),
        }
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.columns
    }
}

#[derive(Default)]
struct Replies {
    queue: VecDeque<Reply>,
    bytes: usize,
    overflowed: bool,
}

enum Reply {
    Bytes(Vec<u8>),
    Color(usize, Arc<dyn Fn(Rgb) -> String + Send + Sync>),
    Size(Arc<dyn Fn(WindowSize) -> String + Send + Sync>),
}

#[derive(Clone, Default)]
struct Events(Arc<Mutex<Replies>>);

impl Events {
    fn enqueue(&self, value: Reply) {
        let bytes = match &value {
            Reply::Bytes(bytes) => bytes.len(),
            _ => 0,
        };
        let mut replies = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if replies.overflowed {
            return;
        }
        if replies.queue.len() == MAX_REPLIES
            || bytes > MAX_REPLY_BYTES.saturating_sub(replies.bytes)
        {
            replies.queue.clear();
            replies.bytes = 0;
            replies.overflowed = true;
        } else {
            replies.bytes += bytes;
            replies.queue.push_back(value);
        }
    }
}

impl EventListener for Events {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(value) => self.enqueue(Reply::Bytes(value.into_bytes())),
            Event::ColorRequest(index, formatter) => self.enqueue(Reply::Color(index, formatter)),
            Event::TextAreaSizeRequest(formatter) => self.enqueue(Reply::Size(formatter)),
            _ => {}
        }
        // Window/title/clipboard requests never escape into the application UI.
    }
}

pub struct Terminal {
    term: Term<Events>,
    parser: Processor,
    events: Events,
    scrollback: usize,
    cell_size: (u16, u16),
    semantic_revision: Option<u64>,
    semantic_depth: u8,
    semantic_initialized: bool,
    semantic_view: super::terminal_access::Snapshot,
    semantic_next: super::terminal_access::Snapshot,
}

impl std::fmt::Debug for Terminal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Terminal")
            .field("dimensions", &self.dimensions())
            .field("scrollback_lines", &self.term.history_size())
            .finish_non_exhaustive()
    }
}

impl Default for Terminal {
    fn default() -> Self {
        Self::new(100, 24, MAX_SCROLLBACK)
    }
}

impl Terminal {
    pub fn new(columns: usize, rows: usize, scrollback: usize) -> Self {
        let size = Size::bounded(columns, rows);
        let scrollback = scrollback.min(MAX_SCROLLBACK);
        let events = Events::default();
        let config = Config {
            scrolling_history: scrollback,
            osc52: Osc52::Disabled,
            kitty_keyboard: false,
            ..Config::default()
        };
        let term = Term::new(config, &size, events.clone());
        Self {
            term,
            parser: Processor::default(),
            events,
            scrollback,
            cell_size: (0, 0),
            semantic_revision: Some(0),
            semantic_depth: 0,
            semantic_initialized: false,
            semantic_view: Default::default(),
            semantic_next: Default::default(),
        }
    }

    pub fn semantic_revision(&self) -> Option<u64> {
        self.semantic_revision
    }

    fn semantic_mutation(&mut self, apply: impl FnOnce(&mut Self)) {
        if self.semantic_depth != 0 {
            apply(self);
            return;
        }
        let revision = self.semantic_revision;
        let mut before = std::mem::take(&mut self.semantic_view);
        let mut after = std::mem::take(&mut self.semantic_next);
        if !self.semantic_initialized {
            before.capture(self);
        }
        self.semantic_depth = 1;
        apply(self);
        after.capture(self);
        // Exact compact comparison, no hash collisions. Nested flush/reset is
        // captured once; reset cannot reset the outer generation or buffers.
        self.semantic_revision = if before != after {
            revision.and_then(|value| value.checked_add(1))
        } else {
            revision
        };
        self.semantic_view = after;
        self.semantic_next = before;
        self.semantic_initialized = true;
        self.semantic_depth = 0;
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.semantic_mutation(|this| {
            this.tick(Instant::now());
            this.parser.advance(&mut this.term, bytes);
        });
    }

    pub fn resize(&mut self, columns: usize, rows: usize) {
        self.semantic_mutation(|this| {
            this.finish_output();
            this.term.resize(Size::bounded(columns, rows));
        });
    }

    pub fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// Call from the session's existing polling subscription, even while idle.
    pub fn tick(&mut self, now: Instant) -> bool {
        if self.sync_deadline().is_some_and(|deadline| now >= deadline) {
            self.finish_output();
            true
        } else {
            false
        }
    }

    /// Flush a final incomplete synchronized update before the stream closes.
    pub fn finish_output(&mut self) {
        self.semantic_mutation(|this| {
            if this.sync_deadline().is_some() {
                this.parser.stop_sync(&mut this.term);
            }
        });
    }

    /// Start a new session; never use this to clear an active terminal's output.
    pub fn reset(&mut self) {
        self.semantic_mutation(|this| {
            let (columns, rows) = this.dimensions();
            let focused = this.term.is_focused;
            let cell_size = this.cell_size;
            *this = Self::new(columns, rows, this.scrollback);
            this.term.is_focused = focused;
            this.cell_size = cell_size;
        });
    }

    /// Start a legacy command stream whose output uses bare LF for new lines.
    /// Its owner must keep this view read-only and discard terminal replies.
    pub fn reset_command_stream(&mut self) {
        self.semantic_mutation(|this| {
            this.reset();
            this.term.set_mode(Mode::Named(NamedMode::LineFeedNewLine));
        });
    }

    /// Clear visible output while preserving modes, parser state and pending replies.
    pub fn clear(&mut self) {
        self.semantic_mutation(|this| {
            this.finish_output();
            this.term.clear_screen(ClearMode::All);
            this.term.clear_screen(ClearMode::Saved);
            this.term.goto(0, 0);
            this.term.selection = None;
        });
    }

    pub fn set_cell_size(&mut self, width: u16, height: u16) {
        self.cell_size = (width, height);
    }

    pub fn resolve_color(&self, color: Color) -> Rgb {
        match color {
            Color::Spec(rgb) => rgb,
            Color::Indexed(index) => self.indexed_color(usize::from(index)),
            Color::Named(index) => self.indexed_color(index as usize),
        }
    }

    fn indexed_color(&self, index: usize) -> Rgb {
        if index < alacritty_terminal::term::color::COUNT {
            self.term.colors()[index].unwrap_or_else(|| palette_color(index))
        } else {
            palette_color(256)
        }
    }

    pub fn dimensions(&self) -> (usize, usize) {
        (self.term.columns(), self.term.screen_lines())
    }

    pub fn renderable_content(&self) -> RenderableContent<'_> {
        self.term.renderable_content()
    }

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    #[cfg(test)]
    pub fn history_size(&self) -> usize {
        self.term.history_size()
    }

    pub fn scroll(&mut self, lines: i32) {
        self.semantic_mutation(|this| {
            this.term.scroll_display(Scroll::Delta(lines));
        });
    }

    pub fn scroll_to_bottom(&mut self) {
        self.semantic_mutation(|this| {
            this.term.scroll_display(Scroll::Bottom);
        });
    }

    pub fn set_focused(&mut self, focused: bool) {
        if self.term.is_focused == focused {
            return;
        }
        self.term.is_focused = focused;
        if self.mode().contains(TermMode::FOCUS_IN_OUT) {
            self.events.enqueue(Reply::Bytes(if focused {
                b"\x1b[I".to_vec()
            } else {
                b"\x1b[O".to_vec()
            }));
        }
    }

    fn point_from_view(&self, row: i32, column: usize) -> Point {
        let row = row.clamp(0, self.term.screen_lines() as i32 - 1);
        let line = Line(row - self.display_offset() as i32);
        Point::new(line, Column(column.min(self.term.columns() - 1)))
    }

    /// Coordinates are relative to the displayed viewport, including scrollback.
    pub fn begin_selection(&mut self, row: i32, column: usize, side: Side) {
        self.semantic_mutation(|this| {
            this.term.selection = Some(Selection::new(
                SelectionType::Simple,
                this.point_from_view(row, column),
                side,
            ));
        });
    }

    pub fn update_selection(&mut self, row: i32, column: usize, side: Side) {
        self.semantic_mutation(|this| {
            let point = this.point_from_view(row, column);
            if let Some(selection) = &mut this.term.selection {
                selection.update(point, side);
            }
        });
    }

    pub fn clear_selection(&mut self) {
        self.semantic_mutation(|this| {
            this.term.selection = None;
        });
    }

    pub fn selected_text(&self) -> Option<String> {
        self.term.selection_to_string()
    }

    #[cfg(test)]
    pub fn plain_text(&self) -> String {
        self.term
            .bounds_to_string(
                Point::new(self.term.topmost_line(), Column(0)),
                Point::new(self.term.bottommost_line(), self.term.last_column()),
            )
            .trim_end_matches('\n')
            .to_owned()
    }

    /// The session owner sends these on the existing authenticated input stream.
    /// An overflow is a visible session error, never a silently dropped reply.
    pub fn drain_responses(&mut self) -> Result<Vec<Vec<u8>>, &'static str> {
        let pending = {
            let mut replies = self
                .events
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if replies.overflowed {
                return Err("The terminal reply queue is full.");
            }
            replies.bytes = 0;
            replies.queue.drain(..).collect::<Vec<_>>()
        };
        let size = WindowSize {
            num_cols: self.term.columns() as u16,
            num_lines: self.term.screen_lines() as u16,
            cell_width: self.cell_size.0.min(u16::MAX / self.term.columns() as u16),
            cell_height: self
                .cell_size
                .1
                .min(u16::MAX / self.term.screen_lines() as u16),
        };
        let mut result = Vec::with_capacity(pending.len());
        let mut bytes = 0usize;
        for reply in pending {
            let value = match reply {
                Reply::Bytes(value) => value,
                Reply::Color(index, format) => format(self.indexed_color(index)).into_bytes(),
                Reply::Size(format) => format(size).into_bytes(),
            };
            if value.len() > MAX_REPLY_BYTES.saturating_sub(bytes) {
                self.events
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .overflowed = true;
                return Err("The terminal reply queue is full.");
            }
            bytes += value.len();
            result.push(value);
        }
        Ok(result)
    }
}

/// Match the bundled Android terminal, including indexed color queries.
pub fn palette_color(index: usize) -> Rgb {
    const ANSI: [u32; 16] = [
        0x111214, 0xd96f76, 0x7db88b, 0xd49a55, 0x8ab4f8, 0xc58af9, 0x76c7c0, 0xe7e8eb, 0x737780,
        0xef8b91, 0x95cda1, 0xe5af6d, 0xadc9fa, 0xd8affb, 0x95d8d2, 0xffffff,
    ];
    let rgb = |value: u32| Rgb {
        r: (value >> 16) as u8,
        g: (value >> 8) as u8,
        b: value as u8,
    };
    match index {
        0..=15 => rgb(ANSI[index]),
        16..=231 => {
            let value = index - 16;
            let component = |index: usize| {
                if index == 0 {
                    0
                } else {
                    (55 + 40 * index) as u8
                }
            };
            Rgb {
                r: component(value / 36),
                g: component((value / 6) % 6),
                b: component(value % 6),
            }
        }
        232..=255 => {
            let value = (8 + 10 * (index - 232)) as u8;
            Rgb {
                r: value,
                g: value,
                b: value,
            }
        }
        257 => rgb(0x111214),
        258 => rgb(0x8ab4f8),
        259..=266 | 268 => {
            let color = rgb(if index == 268 {
                0xe7e8eb
            } else {
                ANSI[index - 259]
            });
            let dim = |value: u8| (u16::from(value) * 2 / 3) as u8;
            Rgb {
                r: dim(color.r),
                g: dim(color.g),
                b: dim(color.b),
            }
        }
        267 => rgb(0xffffff),
        _ => rgb(0xe7e8eb),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::term::cell::Flags;
    use alacritty_terminal::vte::ansi::{Color, NamedColor};

    fn cells(terminal: &Terminal) -> Vec<(Point, char, Color, Color, Flags, Vec<char>)> {
        terminal
            .renderable_content()
            .display_iter
            .map(|indexed| {
                (
                    indexed.point,
                    indexed.cell.c,
                    indexed.cell.fg,
                    indexed.cell.bg,
                    indexed.cell.flags,
                    indexed.cell.zerowidth().unwrap_or_default().to_vec(),
                )
            })
            .collect()
    }

    #[test]
    fn byte_chunking_preserves_utf8_and_terminal_controls() {
        let bytes = "left \u{754c} e\u{301}\x1b[31m red\x1b[0m\nnext".as_bytes();
        let mut whole = Terminal::new(30, 4, 5);
        whole.feed(bytes);
        for split in 0..=bytes.len() {
            let mut chunked = Terminal::new(30, 4, 5);
            chunked.feed(&bytes[..split]);
            chunked.feed(&bytes[split..]);
            assert_eq!(cells(&chunked), cells(&whole), "split {split}");
        }
    }

    #[test]
    fn bare_line_feed_keeps_the_current_column() {
        let mut terminal = Terminal::new(20, 4, 5);
        terminal.feed(b"abc\nZ");
        assert_eq!(terminal.term.grid()[Line(1)][Column(3)].c, 'Z');
        assert_eq!(terminal.term.grid()[Line(1)][Column(0)].c, ' ');
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(1), Column(4))
        );
    }

    #[test]
    fn carriage_return_keeps_the_row_and_resets_the_column() {
        let mut terminal = Terminal::new(20, 4, 5);
        terminal.feed(b"abc\rZ");
        assert_eq!(terminal.plain_text(), "Zbc");
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(0), Column(1))
        );
    }

    #[test]
    fn crlf_advances_the_row_and_resets_the_column() {
        let mut terminal = Terminal::new(20, 4, 5);
        terminal.feed(b"abc\r\nZ");
        assert_eq!(terminal.plain_text(), "abc\nZ");
        assert_eq!(terminal.term.grid()[Line(1)][Column(0)].c, 'Z');
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(1), Column(1))
        );
    }

    #[test]
    fn explicit_newline_mode_survives_clear_but_not_session_reset() {
        let mut terminal = Terminal::new(20, 4, 5);
        terminal.feed(b"\x1b[20hab\nC");
        assert_eq!(terminal.plain_text(), "ab\nC");
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(1), Column(1))
        );
        terminal.clear();
        terminal.feed(b"ab\nD");
        assert_eq!(terminal.plain_text(), "ab\nD");
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(1), Column(1))
        );
        terminal.feed(b"\x1b[20l");
        terminal.clear();
        terminal.feed(b"ab\nE");
        assert_eq!(terminal.term.grid()[Line(1)][Column(2)].c, 'E');
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(1), Column(3))
        );
        terminal.feed(b"\x1b[20h");
        terminal.reset();
        terminal.feed(b"ab\nF");
        assert_eq!(terminal.term.grid()[Line(1)][Column(2)].c, 'F');
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(1), Column(3))
        );
    }

    #[test]
    fn newline_mode_formats_lf_vt_ff_without_changing_index_or_next_line() {
        for control in *b"\n\x0b\x0c" {
            let mut normal = Terminal::new(20, 4, 5);
            normal.feed(b"ab");
            normal.feed(&[control, b'Z']);
            assert_eq!(normal.term.grid()[Line(1)][Column(2)].c, 'Z');

            let mut newline = Terminal::new(20, 4, 5);
            newline.feed(b"\x1b[20hab");
            newline.feed(&[control, b'Z']);
            assert_eq!(newline.term.grid()[Line(1)][Column(0)].c, 'Z');
            assert_eq!(
                newline.renderable_content().cursor.point,
                Point::new(Line(1), Column(1))
            );
        }

        let mut terminal = Terminal::new(20, 4, 5);
        terminal.feed(b"\x1b[20hab\x1bDq");
        assert_eq!(terminal.term.grid()[Line(1)][Column(2)].c, 'q');
        terminal.feed(b"\x1bEq");
        assert_eq!(terminal.term.grid()[Line(2)][Column(0)].c, 'q');
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(2), Column(1))
        );
    }

    #[test]
    fn buffered_newline_mode_preserves_string_controls_and_chunk_boundaries() {
        let bytes = "\x1b[?2026h\x1b[20hab\n\u{754c}\x1b]2;ignored\n title\x07\x1bPqignored\n payload\x1b\\\ne\u{301}\x1b[20l\x1b[?2026l".as_bytes();
        let mut whole = Terminal::new(20, 4, 5);
        whole.feed(bytes);
        assert_eq!(whole.plain_text(), "ab\n\u{754c}\ne\u{301}");
        assert!(!whole.mode().contains(TermMode::LINE_FEED_NEW_LINE));
        assert!(whole.sync_deadline().is_none());
        for split in 0..=bytes.len() {
            let mut chunked = Terminal::new(20, 4, 5);
            chunked.feed(&bytes[..split]);
            chunked.feed(&bytes[split..]);
            assert_eq!(cells(&chunked), cells(&whole), "split {split}");
            assert_eq!(
                chunked.renderable_content().cursor.point,
                whole.renderable_content().cursor.point,
                "split {split}"
            );
            assert!(!chunked.mode().contains(TermMode::LINE_FEED_NEW_LINE));
            assert!(chunked.sync_deadline().is_none());
        }

        let mut final_output = Terminal::new(20, 4, 5);
        final_output.feed(b"\x1b[?2026h\x1b[20hab\nZ");
        assert!(final_output.plain_text().is_empty());
        final_output.finish_output();
        assert_eq!(final_output.plain_text(), "ab\nZ");
    }

    #[test]
    fn command_stream_output_preserves_chunked_utf8_and_cr_lf_controls() {
        let bytes = "one \u{754c}\ne\u{301}\nthird\rTH\x1b[K".as_bytes();
        let mut whole = Terminal::new(20, 4, 5);
        whole.reset_command_stream();
        whole.feed(bytes);
        assert_eq!(whole.plain_text(), "one \u{754c}\ne\u{301}\nTH");
        assert_eq!(
            whole.renderable_content().cursor.point,
            Point::new(Line(2), Column(2))
        );
        for split in 0..=bytes.len() {
            let mut chunked = Terminal::new(20, 4, 5);
            chunked.reset_command_stream();
            chunked.feed(&bytes[..split]);
            chunked.feed(&bytes[split..]);
            assert_eq!(cells(&chunked), cells(&whole), "split {split}");
            assert_eq!(
                chunked.renderable_content().cursor.point,
                whole.renderable_content().cursor.point
            );
        }
    }

    #[test]
    fn command_stream_clear_retains_mode_but_pty_reset_restores_default() {
        let mut terminal = Terminal::new(20, 4, 5);
        terminal.reset_command_stream();
        terminal.feed(b"prior output");
        terminal.clear();
        terminal.feed(b"abc\nZ");
        assert_eq!(terminal.plain_text(), "abc\nZ");
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(1), Column(1))
        );
        terminal.reset();
        terminal.feed(b"abc\nZ");
        let mut pty = Terminal::new(20, 4, 5);
        pty.feed(b"abc\nZ");
        assert_eq!(cells(&terminal), cells(&pty));
        assert_eq!(terminal.term.grid()[Line(1)][Column(3)].c, 'Z');
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(1), Column(4))
        );
    }

    #[test]
    fn crlf_lines_and_carriage_return_progress_updates_work() {
        let mut terminal = Terminal::new(20, 4, 5);
        terminal.feed(b"progress 10%\rprogress 2%\x1b[K\r\none\r\ntwo");
        assert_eq!(terminal.plain_text(), "progress 2%\none\ntwo");
    }

    #[test]
    fn alternate_screen_returns_to_the_saved_primary_screen() {
        let mut terminal = Terminal::new(20, 4, 5);
        terminal.feed(b"primary\x1b[?1049h\x1b[Halternate");
        assert!(terminal.mode().contains(TermMode::ALT_SCREEN));
        assert!(terminal.plain_text().contains("alternate"));
        terminal.feed(b"\x1b[?1049l");
        assert!(!terminal.mode().contains(TermMode::ALT_SCREEN));
        assert_eq!(terminal.plain_text(), "primary");
    }

    #[test]
    fn resize_reflows_wrapped_text_without_losing_its_bytes() {
        let mut terminal = Terminal::new(12, 4, 20);
        terminal.feed(b"abcdefghijklmnopqrstuvwx");
        let before = terminal.plain_text();
        terminal.resize(6, 6);
        assert_eq!(terminal.plain_text(), before);
        terminal.resize(18, 4);
        assert_eq!(terminal.plain_text(), before);
    }

    #[test]
    fn cursor_sgr_and_wide_combining_cells_are_real_model_state() {
        let mut terminal = Terminal::new(20, 4, 5);
        terminal.feed("\x1b[31;1m\u{754c}e\u{301}\x1b[0m\x1b[2;3HQ".as_bytes());
        let grid = terminal.term.grid();
        assert_eq!(grid[Line(0)][Column(0)].fg, Color::Named(NamedColor::Red));
        assert!(
            grid[Line(0)][Column(0)]
                .flags
                .contains(Flags::BOLD | Flags::WIDE_CHAR)
        );
        assert!(
            grid[Line(0)][Column(1)]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        );
        assert_eq!(grid[Line(0)][Column(2)].zerowidth(), Some(&['\u{301}'][..]));
        assert_eq!(grid[Line(1)][Column(2)].c, 'Q');
        assert_eq!(
            terminal.renderable_content().cursor.point,
            Point::new(Line(1), Column(3))
        );
    }

    #[test]
    fn saved_scrollback_erase_preserves_visible_output() {
        let mut terminal = Terminal::new(20, 2, 5);
        terminal.feed(b"history\r\none\r\ntwo");
        assert!(terminal.history_size() > 0);
        terminal.feed(b"\x1b[3J");
        assert_eq!(terminal.history_size(), 0);
        assert_eq!(terminal.plain_text(), "one\ntwo");
    }

    #[test]
    fn scrollback_and_dimensions_are_clamped() {
        let mut terminal = Terminal::new(usize::MAX, usize::MAX, usize::MAX);
        assert_eq!(terminal.dimensions(), (MAX_COLUMNS, MAX_ROWS));
        for _ in 0..800 {
            terminal.feed(b"row\n");
        }
        assert!(terminal.history_size() <= MAX_SCROLLBACK);
        terminal.resize(0, 0);
        assert_eq!(terminal.dimensions(), (2, 1));
    }

    #[test]
    fn selection_is_viewport_relative_even_when_scrolled() {
        let mut terminal = Terminal::new(20, 2, 5);
        terminal.feed(b"first\r\nsecond\r\nthird");
        terminal.scroll(1);
        terminal.begin_selection(0, 0, Side::Left);
        terminal.update_selection(0, 4, Side::Right);
        assert_eq!(terminal.selected_text().as_deref(), Some("first"));
        terminal.clear_selection();
        assert!(terminal.selected_text().is_none());
    }

    #[test]
    fn parser_replies_are_bounded_and_clipboard_controls_are_inert() {
        let mut terminal = Terminal::default();
        terminal.feed(b"\x1b]52;c;cHJpdmF0ZQ==\x07\x1b]52;c;?\x07");
        assert!(terminal.drain_responses().unwrap().is_empty());
        terminal.feed(b"\x1b[6n");
        assert_eq!(
            terminal.drain_responses().unwrap(),
            vec![b"\x1b[1;1R".to_vec()]
        );
        for _ in 0..=MAX_REPLIES {
            terminal.feed(b"\x1b[6n");
        }
        assert!(terminal.drain_responses().is_err());
    }

    #[test]
    fn focus_reports_follow_only_real_focus_changes() {
        let mut terminal = Terminal::default();
        terminal.set_focused(false);
        terminal.feed(b"\x1b[?1004h");
        terminal.set_focused(true);
        terminal.set_focused(true);
        terminal.set_focused(false);
        assert_eq!(
            terminal.drain_responses().unwrap(),
            vec![b"\x1b[I".to_vec(), b"\x1b[O".to_vec()]
        );
    }

    #[test]
    fn size_and_color_queries_use_actual_render_metadata() {
        let mut terminal = Terminal::new(100, 24, 5);
        terminal.set_cell_size(10, 20);
        terminal.feed(b"\x1b[18t\x1b[14t\x1b]10;?\x07");
        let replies = terminal.drain_responses().unwrap();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0], b"\x1b[8;24;100t");
        assert_eq!(replies[1], b"\x1b[4;480;1000t");
        assert!(String::from_utf8_lossy(&replies[2]).contains("rgb:e7e7/e8e8/ebeb"));
        terminal.feed(b"\x1b]10;#123456\x07\x1b]10;?\x07");
        let replies = terminal.drain_responses().unwrap();
        assert!(String::from_utf8_lossy(&replies[0]).contains("rgb:1212/3434/5656"));
        assert_eq!(
            terminal.resolve_color(Color::Named(NamedColor::Foreground)),
            Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56
            }
        );
    }

    #[test]
    fn live_clear_preserves_split_utf8_modes_and_pending_replies() {
        let mut terminal = Terminal::default();
        terminal.feed(b"\x1b[?2004h\x1b[6n");
        terminal.feed(&[0xe7, 0x95]);
        terminal.clear();
        terminal.feed(&[0x8c]);
        assert_eq!(terminal.plain_text(), "\u{754c}");
        assert!(terminal.mode().contains(TermMode::BRACKETED_PASTE));
        assert_eq!(
            terminal.drain_responses().unwrap(),
            vec![b"\x1b[1;1R".to_vec()]
        );
        terminal.reset();
        assert!(terminal.plain_text().is_empty());
        assert!(!terminal.mode().contains(TermMode::BRACKETED_PASTE));
        assert!(terminal.drain_responses().unwrap().is_empty());
    }

    #[test]
    fn synchronized_output_expires_without_more_transport_bytes() {
        let mut terminal = Terminal::default();
        terminal.feed(b"\x1b[?2026hvisible after timeout");
        let deadline = terminal
            .sync_deadline()
            .expect("pending synchronized update");
        assert!(terminal.plain_text().is_empty());
        assert!(!terminal.tick(deadline - std::time::Duration::from_millis(1)));
        assert!(terminal.tick(deadline));
        assert_eq!(terminal.plain_text(), "visible after timeout");
        assert!(terminal.sync_deadline().is_none());
        assert!(!terminal.tick(deadline));
    }

    #[test]
    fn final_output_and_live_clear_finish_buffered_updates() {
        let mut terminal = Terminal::default();
        terminal.feed(b"\x1b[?2026hfinal output");
        terminal.finish_output();
        assert_eq!(terminal.plain_text(), "final output");
        terminal.feed(b"\x1b[?2026hcleared output");
        terminal.clear();
        assert!(terminal.sync_deadline().is_none());
        assert!(terminal.plain_text().is_empty());
        terminal.feed(b"\x1b[?2026hnew\x1b[?2026l");
        assert_eq!(terminal.plain_text(), "new");
        assert!(terminal.sync_deadline().is_none());
    }

    #[test]
    fn pixel_size_query_products_fit_the_protocol_after_resize() {
        let mut terminal = Terminal::new(100, 24, 5);
        terminal.set_cell_size(u16::MAX, u16::MAX);
        for (columns, rows) in [(100, 24), (MAX_COLUMNS, MAX_ROWS), (2, 1)] {
            terminal.resize(columns, rows);
            terminal.feed(b"\x1b[14t");
            let replies = terminal.drain_responses().unwrap();
            let width = (u16::MAX / columns as u16) * columns as u16;
            let height = (u16::MAX / rows as u16) * rows as u16;
            assert_eq!(
                replies,
                vec![format!("\x1b[4;{height};{width}t").into_bytes()]
            );
        }
    }
}

#[cfg(test)]
#[path = "terminal_revision_tests.rs"]
mod semantic_revision_tests;
