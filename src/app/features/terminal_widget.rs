//! Native terminal grid. The parser and screen live in the vetted Alacritty model.
use super::terminal::Terminal;
use alacritty_terminal::index::Side;
use alacritty_terminal::term::{TermMode, cell::Flags};
use alacritty_terminal::vte::ansi::{Color as TerminalColor, CursorShape, NamedColor};
use iced::advanced::renderer::Renderer as _;
use iced::advanced::text::{self, Paragraph, Renderer as TextRenderer};
use iced::advanced::widget::operation::{Focusable, Operation};
use iced::advanced::widget::{Id, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, input_method, layout, mouse, renderer};
use iced::{
    Border, Color, Element, Event as IcedEvent, Font, Length, Pixels, Point, Rectangle, Renderer,
    Size, Theme, alignment, font, keyboard, touch, window,
};

const FONT_SIZE: f32 = 14.0;
const LINE_HEIGHT: f32 = 19.0;
const PADDING: f32 = 10.0;
const MAX_INPUT_BYTES: usize = 65_536;
const MAX_COLUMNS: usize = 240;
const MAX_ROWS: usize = 120;

static NEXT_MOUSE_INPUT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_mouse_input_id() -> Option<u64> {
    use std::sync::atomic::Ordering;
    let mut id = NEXT_MOUSE_INPUT_ID.load(Ordering::Relaxed);
    loop {
        let next = id.checked_add(1)?;
        match NEXT_MOUSE_INPUT_ID.compare_exchange(id, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(id),
            Err(current) => id = current,
        }
    }
}

/// Ordered mouse writes carry the release obligation with the admitted press.
/// The controller retains this state when navigation removes the widget.
#[derive(Clone)]
pub enum MouseInput {
    Press {
        id: u64,
        bytes: Vec<u8>,
        release: Vec<u8>,
    },
    Move {
        id: u64,
        bytes: Vec<u8>,
        release: Vec<u8>,
    },
    Release {
        id: u64,
        bytes: Vec<u8>,
    },
}

impl std::fmt::Debug for MouseInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, id, length) = match self {
            Self::Press { id, bytes, .. } => ("Press", id, bytes.len()),
            Self::Move { id, bytes, .. } => ("Move", id, bytes.len()),
            Self::Release { id, bytes } => ("Release", id, bytes.len()),
        };
        f.debug_struct(kind)
            .field("id", id)
            .field("bytes", &length)
            .finish()
    }
}

#[derive(Default)]
pub struct MouseInputState {
    held: Option<(u64, Vec<u8>)>,
    newest_id: u64,
}

impl MouseInputState {
    /// Success means queued by the caller's ordered writer, not remote delivery.
    /// On error the previous admitted release obligation is preserved.
    pub fn dispatch<E>(
        &mut self,
        event: MouseInput,
        mut send: impl FnMut(Vec<u8>) -> Result<(), E>,
    ) -> Result<(), E> {
        match event {
            MouseInput::Press { id, bytes, release } => {
                if id <= self.newest_id || bytes.is_empty() || release.is_empty() {
                    return Ok(());
                }
                self.release(&mut send)?;
                send(bytes)?;
                self.held = Some((id, release));
                self.newest_id = id;
            }
            MouseInput::Move { id, bytes, release } => {
                if !self.matches(id) || bytes.is_empty() || release.is_empty() {
                    return Ok(());
                }
                send(bytes)?;
                self.held = Some((id, release));
            }
            MouseInput::Release { id, bytes } => {
                if !self.matches(id) {
                    return Ok(());
                }
                if bytes.is_empty() {
                    self.release(&mut send)?;
                } else {
                    send(bytes)?;
                    self.held = None;
                }
            }
        }
        Ok(())
    }

    /// Call before hiding/removing the view or invalidating its input epoch.
    /// Failure must close the owning session or retain this cleanup obligation.
    pub fn release<E>(&mut self, mut send: impl FnMut(Vec<u8>) -> Result<(), E>) -> Result<(), E> {
        if let Some((_, bytes)) = &self.held {
            send(bytes.clone())?;
            self.held = None;
        }
        Ok(())
    }

    /// Only settled session termination may discard an unsent release.
    pub fn clear(&mut self) {
        self.held = None;
    }

    #[cfg(test)]
    pub fn has_held_input(&self) -> bool {
        self.held.is_some()
    }

    fn matches(&self, id: u64) -> bool {
        self.held.as_ref().is_some_and(|(held, _)| *held == id)
    }
}

/// UI events contain terminal bytes only after deliberate local input.
#[derive(Clone)]
pub enum Event {
    Input(Vec<u8>),
    Mouse(MouseInput),
    InputError(String),
    Resize {
        columns: usize,
        rows: usize,
        cell_width: u16,
        cell_height: u16,
    },
    FocusChanged(bool),
    Scroll(i32),
    ScrollToBottom,
    SelectStart {
        row: i32,
        column: usize,
        side: Side,
    },
    SelectUpdate {
        row: i32,
        column: usize,
        side: Side,
    },
    ClearSelection,
    TraverseFocus {
        backward: bool,
    },
}

impl std::fmt::Debug for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Commands, clipboard text and IME commits need not enter diagnostic logs.
        match self {
            Self::Input(bytes) => f.debug_tuple("Input").field(&bytes.len()).finish(),
            Self::Mouse(input) => f.debug_tuple("Mouse").field(input).finish(),
            Self::InputError(message) => f.debug_tuple("InputError").field(message).finish(),
            Self::Resize {
                columns,
                rows,
                cell_width,
                cell_height,
            } => f
                .debug_struct("Resize")
                .field("columns", columns)
                .field("rows", rows)
                .field("cell_width", cell_width)
                .field("cell_height", cell_height)
                .finish(),
            Self::FocusChanged(value) => f.debug_tuple("FocusChanged").field(value).finish(),
            Self::Scroll(lines) => f.debug_tuple("Scroll").field(lines).finish(),
            Self::ScrollToBottom => f.write_str("ScrollToBottom"),
            Self::SelectStart { .. } => f.write_str("SelectStart"),
            Self::SelectUpdate { .. } => f.write_str("SelectUpdate"),
            Self::ClearSelection => f.write_str("ClearSelection"),
            Self::TraverseFocus { backward } => {
                f.debug_tuple("TraverseFocus").field(backward).finish()
            }
        }
    }
}

pub fn view<'a>(id: impl Into<Id>, terminal: &'a Terminal, enabled: bool) -> Element<'a, Event> {
    Element::new(TerminalWidget {
        id: id.into(),
        terminal,
        enabled,
    })
}

struct TerminalWidget<'a> {
    id: Id,
    terminal: &'a Terminal,
    enabled: bool,
}

#[derive(Default)]
struct ImeState {
    opened: bool,
    composing: bool,
    preedit: Option<input_method::Preedit>,
}

impl ImeState {
    fn clear(&mut self) {
        *self = Self::default();
    }

    fn update(&mut self, event: &input_method::Event) -> Option<Vec<u8>> {
        match event {
            input_method::Event::Opened => {
                self.opened = true;
                self.preedit = Some(input_method::Preedit::new());
                None
            }
            input_method::Event::Closed => {
                self.clear();
                None
            }
            input_method::Event::Preedit(content, selection) => {
                self.opened = true;
                self.composing = !content.is_empty();
                self.preedit = Some(input_method::Preedit {
                    content: content.clone(),
                    selection: selection.clone(),
                    text_size: Some(Pixels(FONT_SIZE)),
                });
                None
            }
            input_method::Event::Commit(content) => {
                self.composing = false;
                self.preedit = self.opened.then(input_method::Preedit::new);
                (!content.is_empty()).then(|| content.as_bytes().to_vec())
            }
        }
    }
}

struct ViewState {
    id: Id,
    focused: bool,
    reported_focus: bool,
    window_focused: bool,
    enabled: bool,
    selecting: bool,
    mouse_button: Option<u8>,
    mouse_id: Option<u64>,
    mouse_mode: TermMode,
    mouse_modifiers: keyboard::Modifiers,
    mouse_position: (i32, usize),
    modifiers: keyboard::Modifiers,
    ime: ImeState,
    cell: Size,
    geometry: Option<(usize, usize, u16, u16)>,
    wheel_remainder: f32,
}

impl ViewState {
    fn new(id: Id, enabled: bool) -> Self {
        Self {
            id,
            focused: false,
            reported_focus: false,
            window_focused: true,
            enabled,
            selecting: false,
            mouse_button: None,
            mouse_id: None,
            mouse_mode: TermMode::empty(),
            mouse_modifiers: keyboard::Modifiers::empty(),
            mouse_position: (0, 0),
            modifiers: keyboard::Modifiers::empty(),
            ime: ImeState::default(),
            cell: Size::new(8.0, LINE_HEIGHT),
            geometry: None,
            wheel_remainder: 0.0,
        }
    }

    fn reconcile(&mut self, id: &Id, enabled: bool) {
        if self.id != *id {
            *self = Self::new(id.clone(), enabled);
        }
        self.enabled = enabled;
        if !enabled {
            self.ime.clear();
            self.mouse_button = None;
            self.mouse_id = None;
        }
    }

    fn accepts_input(&self) -> bool {
        self.enabled && self.focused && self.window_focused
    }

    fn interacts(&self) -> bool {
        self.focused && self.window_focused
    }
}

impl Focusable for ViewState {
    fn is_focused(&self) -> bool {
        self.focused
    }
    fn focus(&mut self) {
        self.focused = true;
    }
    fn unfocus(&mut self) {
        self.focused = false;
        self.selecting = false;
        self.ime.clear();
    }
}

impl Widget<Event, Theme, Renderer> for TerminalWidget<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<ViewState>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(ViewState::new(self.id.clone(), self.enabled))
    }
    fn diff(&self, tree: &mut Tree) {
        tree.state
            .downcast_mut::<ViewState>()
            .reconcile(&self.id, self.enabled);
    }
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<ViewState>();
        let paragraph = <Renderer as TextRenderer>::Paragraph::with_text(text_spec(
            "M",
            Size::new(f32::INFINITY, LINE_HEIGHT),
            Font::MONOSPACE,
        ));
        state.cell = Size::new(paragraph.min_width().max(1.0), LINE_HEIGHT);
        let (columns, rows) = self.terminal.dimensions();
        let natural = Size::new(
            columns as f32 * state.cell.width + 2.0 * PADDING,
            rows as f32 * state.cell.height + 2.0 * PADDING,
        );
        let mut size = limits.resolve(Length::Fill, Length::Fill, natural);
        if !size.width.is_finite() {
            size.width = natural.width;
        }
        if !size.height.is_finite() {
            size.height = natural.height;
        }
        layout::Node::new(size)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<ViewState>();
        state.reconcile(&self.id, self.enabled);
        operation.focusable(Some(&self.id), layout.bounds(), state);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &IcedEvent,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Event>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<ViewState>();
        state.reconcile(&self.id, self.enabled);
        let bounds = layout.bounds();
        let inside = cursor.is_over(bounds) && cursor.is_over(*viewport);
        let mode = self.terminal.mode();
        let can_mouse = self.enabled
            && mode.intersects(TermMode::MOUSE_MODE)
            && !state.modifiers.contains(keyboard::Modifiers::SHIFT);
        let previous_focus = state.accepts_input();
        if !state.interacts() {
            release_mouse(state, shell);
        }

        match event {
            IcedEvent::Window(window::Event::Focused) => state.window_focused = true,
            IcedEvent::Window(window::Event::Unfocused) => {
                release_mouse(state, shell);
                state.window_focused = false;
                state.selecting = false;
                state.mouse_button = None;
                state.mouse_id = None;
                state.ime.clear();
            }
            IcedEvent::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = *modifiers;
            }
            IcedEvent::Mouse(mouse::Event::ButtonPressed(button)) => {
                if !inside || shell.is_event_captured() {
                    release_mouse(state, shell);
                    state.unfocus();
                } else {
                    state.focused = true;
                    if let Some(position) = cursor.position() {
                        let (row, column, side) =
                            hit_cell(position, bounds, state.cell, self.terminal.dimensions());
                        if can_mouse && let Some(code) = mouse_code(*button) {
                            release_mouse(state, shell);
                            let bytes =
                                mouse_report(code, row, column, true, mode, state.modifiers);
                            if !bytes.is_empty() {
                                if let Some(id) = next_mouse_input_id() {
                                    state.mouse_button = Some(code);
                                    state.mouse_id = Some(id);
                                    state.mouse_mode = mode;
                                    state.mouse_modifiers = state.modifiers;
                                    state.mouse_position = (row, column);
                                    shell.publish(Event::Mouse(MouseInput::Press {
                                        id,
                                        bytes,
                                        release: mouse_release(
                                            code,
                                            row,
                                            column,
                                            mode,
                                            state.modifiers,
                                        ),
                                    }));
                                } else {
                                    shell.publish(Event::InputError("Mouse input identifier limit reached; restart the application".into()));
                                }
                            }
                        } else if *button == mouse::Button::Left {
                            state.selecting = true;
                            shell.publish(Event::SelectStart { row, column, side });
                        } else if *button == mouse::Button::Middle && self.enabled {
                            publish_paste(
                                shell,
                                clipboard.read(iced::advanced::clipboard::Kind::Primary),
                                mode,
                            );
                        }
                    }
                    shell.capture_event();
                }
            }
            IcedEvent::Mouse(mouse::Event::ButtonReleased(button)) => {
                if state.mouse_button.is_some() && state.mouse_button == mouse_code(*button) {
                    if let Some(position) = cursor.position() {
                        let (row, column, _) =
                            hit_cell(position, bounds, state.cell, self.terminal.dimensions());
                        state.mouse_position = (row, column);
                    }
                    release_mouse(state, shell);
                    shell.capture_event();
                }
                state.selecting = false;
            }
            IcedEvent::Mouse(mouse::Event::CursorMoved { position }) => {
                if state.selecting && state.interacts() {
                    let (row, column, side) =
                        hit_cell(*position, bounds, state.cell, self.terminal.dimensions());
                    shell.publish(Event::SelectUpdate { row, column, side });
                    shell.capture_event();
                } else if inside
                    && state.accepts_input()
                    && can_mouse
                    && (mode.contains(TermMode::MOUSE_MOTION)
                        || (mode.contains(TermMode::MOUSE_DRAG) && state.mouse_button.is_some()))
                {
                    let (row, column, _) =
                        hit_cell(*position, bounds, state.cell, self.terminal.dimensions());
                    state.mouse_position = (row, column);
                    let bytes = mouse_report(
                        32 + state.mouse_button.unwrap_or(3),
                        row,
                        column,
                        true,
                        mode,
                        state.modifiers,
                    );
                    if let (Some(id), Some(button)) = (state.mouse_id, state.mouse_button) {
                        shell.publish(Event::Mouse(MouseInput::Move {
                            id,
                            bytes,
                            release: mouse_release(
                                button,
                                row,
                                column,
                                state.mouse_mode,
                                state.mouse_modifiers,
                            ),
                        }));
                    } else {
                        // All-motion hover has no paired button-release obligation.
                        publish_input(shell, bytes);
                    }
                    shell.capture_event();
                }
            }
            IcedEvent::Mouse(mouse::Event::WheelScrolled { delta }) if inside => {
                let amount = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => *y * 3.0,
                    mouse::ScrollDelta::Pixels { y, .. } => *y / state.cell.height,
                };
                state.wheel_remainder += amount;
                let lines = state.wheel_remainder.trunc().clamp(-120.0, 120.0) as i32;
                state.wheel_remainder -= lines as f32;
                if lines != 0 {
                    if can_mouse && let Some(position) = cursor.position() {
                        let (row, column, _) =
                            hit_cell(position, bounds, state.cell, self.terminal.dimensions());
                        let code = if lines > 0 { 64 } else { 65 };
                        let mut bytes = Vec::new();
                        for _ in 0..lines.unsigned_abs() {
                            bytes.extend(mouse_report(
                                code,
                                row,
                                column,
                                true,
                                mode,
                                state.modifiers,
                            ));
                        }
                        publish_input(shell, bytes);
                    } else if self.enabled
                        && mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
                        && !state.modifiers.contains(keyboard::Modifiers::SHIFT)
                    {
                        let key = keyboard::Key::Named(if lines > 0 {
                            keyboard::key::Named::ArrowUp
                        } else {
                            keyboard::key::Named::ArrowDown
                        });
                        if let Some(bytes) = encode_key(&key, None, state.modifiers, mode) {
                            publish_input(shell, bytes.repeat(lines.unsigned_abs() as usize));
                        }
                    } else {
                        shell.publish(Event::Scroll(lines));
                    }
                }
                shell.capture_event();
            }
            IcedEvent::Touch(touch::Event::FingerPressed { position, .. }) => {
                if bounds.contains(*position)
                    && viewport.contains(*position)
                    && !shell.is_event_captured()
                {
                    state.focused = true;
                    state.selecting = true;
                    let (row, column, side) =
                        hit_cell(*position, bounds, state.cell, self.terminal.dimensions());
                    shell.publish(Event::SelectStart { row, column, side });
                    shell.capture_event();
                } else {
                    release_mouse(state, shell);
                    state.unfocus();
                }
            }
            IcedEvent::Touch(touch::Event::FingerMoved { position, .. }) if state.selecting => {
                let (row, column, side) =
                    hit_cell(*position, bounds, state.cell, self.terminal.dimensions());
                shell.publish(Event::SelectUpdate { row, column, side });
                shell.capture_event();
            }
            IcedEvent::Touch(
                touch::Event::FingerLifted { .. } | touch::Event::FingerLost { .. },
            ) => {
                state.selecting = false;
            }
            IcedEvent::Keyboard(keyboard::Event::KeyPressed {
                modified_key,
                modifiers,
                text,
                ..
            }) => {
                handle_key_press(
                    self.terminal,
                    state,
                    modified_key,
                    *modifiers,
                    text.as_deref(),
                    clipboard,
                    shell,
                );
            }
            IcedEvent::InputMethod(input)
                if state.accepts_input() && !shell.is_event_captured() =>
            {
                if matches!(input, input_method::Event::Preedit(content, _) if !content.is_empty())
                {
                    shell.publish(Event::ScrollToBottom);
                }
                if let Some(bytes) = state.ime.update(input) {
                    shell.publish(Event::ClearSelection);
                    publish_input(shell, bytes);
                }
                shell.capture_event();
                shell.request_redraw();
            }
            IcedEvent::Window(window::Event::RedrawRequested(_)) => {
                let geometry = geometry(bounds, state.cell);
                if state.geometry != Some(geometry) {
                    state.geometry = Some(geometry);
                    shell.publish(Event::Resize {
                        columns: geometry.0,
                        rows: geometry.1,
                        cell_width: geometry.2,
                        cell_height: geometry.3,
                    });
                }
                if state.accepts_input() {
                    let content = self.terminal.renderable_content();
                    let point = content.cursor.point;
                    let (columns, rows) = self.terminal.dimensions();
                    let row = (point.line.0 + content.display_offset as i32)
                        .clamp(0, rows.saturating_sub(1) as i32);
                    let column = point.column.0.min(columns.saturating_sub(1));
                    let cursor = Rectangle {
                        x: bounds.x + PADDING + column as f32 * state.cell.width,
                        y: bounds.y + PADDING + row as f32 * state.cell.height,
                        width: state.cell.width,
                        height: state.cell.height,
                    };
                    shell.request_input_method(&input_method::InputMethod::Enabled {
                        cursor,
                        purpose: input_method::Purpose::Terminal,
                        preedit: state.ime.preedit.clone(),
                    });
                }
            }
            _ => {}
        }
        let focused = state.accepts_input();
        if state.reported_focus != focused {
            state.reported_focus = focused;
            shell.publish(Event::FocusChanged(focused));
        }
        if previous_focus != focused {
            shell.request_redraw();
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        let state = tree.state.downcast_ref::<ViewState>();
        let background = rgb(self
            .terminal
            .resolve_color(TerminalColor::Named(NamedColor::Background)));
        let foreground = rgb(self
            .terminal
            .resolve_color(TerminalColor::Named(NamedColor::Foreground)));
        let cursor_color = rgb(self
            .terminal
            .resolve_color(TerminalColor::Named(NamedColor::Cursor)));
        renderer.with_layer(clip, |renderer| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    ..Default::default()
                },
                background,
            );
            let content = self.terminal.renderable_content();
            let display_offset = content.display_offset as i32;
            let selection = content.selection;
            let selection_cursor = content.cursor;
            for indexed in content.display_iter {
                let row = indexed.point.line.0 + display_offset;
                let col = indexed.point.column.0;
                if row < 0 {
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
                    2.0
                } else {
                    1.0
                };
                let area = Rectangle {
                    x: bounds.x + PADDING + col as f32 * state.cell.width,
                    y: bounds.y + PADDING + row as f32 * state.cell.height,
                    width: state.cell.width * width,
                    height: state.cell.height,
                };
                if !area.intersects(&clip) {
                    continue;
                }
                let mut fg = rgb(self.terminal.resolve_color(cell.fg));
                let mut bg = rgb(self.terminal.resolve_color(cell.bg));
                if cell.flags.contains(Flags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if cell.flags.contains(Flags::DIM) {
                    fg = mix(fg, bg, 0.55);
                }
                let selected = selection.as_ref().is_some_and(|range| {
                    range.contains_cell(&indexed, selection_cursor.point, selection_cursor.shape)
                });
                if selected {
                    bg = Color::from_rgb8(42, 45, 51);
                    fg = Color::from_rgb8(231, 232, 235);
                }
                if bg != background {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: area,
                            ..Default::default()
                        },
                        bg,
                    );
                }
                if !cell.flags.contains(Flags::HIDDEN)
                    && (cell.c != ' ' || cell.zerowidth().is_some_and(|extra| !extra.is_empty()))
                {
                    let mut value = cell.c.to_string();
                    if let Some(extra) = cell.zerowidth() {
                        value.extend(extra);
                    }
                    let font = Font {
                        weight: if cell.flags.contains(Flags::BOLD) {
                            font::Weight::Bold
                        } else {
                            font::Weight::Normal
                        },
                        style: if cell.flags.contains(Flags::ITALIC) {
                            font::Style::Italic
                        } else {
                            font::Style::Normal
                        },
                        ..Font::MONOSPACE
                    };
                    renderer.fill_text(
                        text_spec(value, area.size(), font),
                        area.position(),
                        fg,
                        clip,
                    );
                }
                if cell
                    .flags
                    .intersects(Flags::UNDERLINE | Flags::DOUBLE_UNDERLINE)
                {
                    line(renderer, area.x, area.y + area.height - 2.0, area.width, fg);
                }
                if cell.flags.contains(Flags::DOUBLE_UNDERLINE) {
                    line(renderer, area.x, area.y + area.height - 4.0, area.width, fg);
                }
                if cell.flags.contains(Flags::STRIKEOUT) {
                    line(
                        renderer,
                        area.x,
                        area.y + area.height * 0.55,
                        area.width,
                        fg,
                    );
                }
            }
            let mut content = self.terminal.renderable_content();
            let row = content.cursor.point.line.0 + content.display_offset as i32;
            let (_, rows) = self.terminal.dimensions();
            if row >= 0 && (row as usize) < rows && content.cursor.shape != CursorShape::Hidden {
                let cursor_width = content
                    .display_iter
                    .find(|cell| cell.point == content.cursor.point)
                    .map_or(1.0, |cell| {
                        if cell.cell.flags.contains(Flags::WIDE_CHAR) {
                            2.0
                        } else {
                            1.0
                        }
                    });
                let mut cursor_area = Rectangle {
                    x: bounds.x + PADDING + content.cursor.point.column.0 as f32 * state.cell.width,
                    y: bounds.y + PADDING + row as f32 * state.cell.height,
                    width: state.cell.width * cursor_width,
                    height: state.cell.height,
                };
                let focused = state.accepts_input();
                let mut fill = cursor_color;
                let border = if !focused || content.cursor.shape == CursorShape::HollowBlock {
                    fill = Color::TRANSPARENT;
                    Border {
                        width: 1.0,
                        color: cursor_color,
                        ..Default::default()
                    }
                } else {
                    match content.cursor.shape {
                        CursorShape::Beam => cursor_area.width = 2.0,
                        CursorShape::Underline => {
                            cursor_area.y += cursor_area.height - 2.0;
                            cursor_area.height = 2.0;
                        }
                        _ => fill.a = 0.42,
                    }
                    Border::default()
                };
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: cursor_area,
                        border,
                        ..Default::default()
                    },
                    fill,
                );
            }
            if state.interacts() {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds,
                        border: Border {
                            width: 2.0,
                            color: theme.palette().primary,
                            radius: 5.0.into(),
                        },
                        ..Default::default()
                    },
                    Color::TRANSPARENT,
                );
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: Rectangle {
                            x: bounds.x + 2.0,
                            y: bounds.y + 2.0,
                            width: (bounds.width - 4.0).max(0.0),
                            height: (bounds.height - 4.0).max(0.0),
                        },
                        border: Border {
                            width: 1.0,
                            color: foreground,
                            radius: 3.0.into(),
                        },
                        ..Default::default()
                    },
                    Color::TRANSPARENT,
                );
            }
        });
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if cursor.is_over(layout.bounds()) && cursor.is_over(*viewport) {
            mouse::Interaction::Text
        } else {
            mouse::Interaction::None
        }
    }
}

fn text_spec<T>(content: T, bounds: Size, font: Font) -> text::Text<T> {
    text::Text {
        content,
        bounds,
        size: Pixels(FONT_SIZE),
        line_height: text::LineHeight::Absolute(Pixels(LINE_HEIGHT)),
        font,
        align_x: text::Alignment::Left,
        align_y: alignment::Vertical::Top,
        shaping: text::Shaping::Advanced,
        wrapping: text::Wrapping::None,
    }
}

fn rgb(value: alacritty_terminal::vte::ansi::Rgb) -> Color {
    Color::from_rgb8(value.r, value.g, value.b)
}

fn mix(a: Color, b: Color, a_weight: f32) -> Color {
    Color {
        r: a.r * a_weight + b.r * (1.0 - a_weight),
        g: a.g * a_weight + b.g * (1.0 - a_weight),
        b: a.b * a_weight + b.b * (1.0 - a_weight),
        a: 1.0,
    }
}

fn line(renderer: &mut Renderer, x: f32, y: f32, width: f32, color: Color) {
    renderer.fill_quad(
        renderer::Quad {
            bounds: Rectangle {
                x,
                y,
                width,
                height: 1.0,
            },
            ..Default::default()
        },
        color,
    );
}

fn geometry(bounds: Rectangle, cell: Size) -> (usize, usize, u16, u16) {
    let columns = ((bounds.width - 2.0 * PADDING).max(0.0) / cell.width.max(1.0)).floor() as usize;
    let rows = ((bounds.height - 2.0 * PADDING).max(0.0) / cell.height.max(1.0)).floor() as usize;
    (
        columns.clamp(2, MAX_COLUMNS),
        rows.clamp(1, MAX_ROWS),
        cell.width.round().clamp(1.0, f32::from(u16::MAX)) as u16,
        cell.height.round().clamp(1.0, f32::from(u16::MAX)) as u16,
    )
}

fn hit_cell(
    position: Point,
    bounds: Rectangle,
    cell: Size,
    dimensions: (usize, usize),
) -> (i32, usize, Side) {
    let x = (position.x - bounds.x - PADDING).max(0.0) / cell.width.max(1.0);
    let y = (position.y - bounds.y - PADDING).max(0.0) / cell.height.max(1.0);
    let column = (x.floor() as usize).min(dimensions.0.saturating_sub(1));
    let row = (y.floor() as usize).min(dimensions.1.saturating_sub(1));
    (
        row as i32,
        column,
        if x.fract() < 0.5 {
            Side::Left
        } else {
            Side::Right
        },
    )
}

fn handle_key_press(
    terminal: &Terminal,
    state: &mut ViewState,
    modified_key: &keyboard::Key,
    modifiers: keyboard::Modifiers,
    text: Option<&str>,
    clipboard: &mut dyn Clipboard,
    shell: &mut Shell<'_, Event>,
) {
    if !state.interacts() || shell.is_event_captured() {
        return;
    }
    state.modifiers = modifiers;
    let mode = terminal.mode();
    let readonly_tab =
        !state.enabled && (modifiers.is_empty() || modifiers == keyboard::Modifiers::SHIFT);
    if matches!(
        modified_key.as_ref(),
        keyboard::Key::Named(keyboard::key::Named::Tab)
    ) && (modifiers.contains(keyboard::Modifiers::CTRL) || readonly_tab)
    {
        release_mouse(state, shell);
        state.ime.clear();
        shell.publish(Event::TraverseFocus {
            backward: modifiers.contains(keyboard::Modifiers::SHIFT),
        });
    } else if modifiers == keyboard::Modifiers::SHIFT
        && matches!(
            modified_key.as_ref(),
            keyboard::Key::Named(
                keyboard::key::Named::PageUp
                    | keyboard::key::Named::PageDown
                    | keyboard::key::Named::Home
                    | keyboard::key::Named::End
            )
        )
    {
        let (_, rows) = terminal.dimensions();
        let page = rows.saturating_sub(1).max(1) as i32;
        match modified_key.as_ref() {
            keyboard::Key::Named(keyboard::key::Named::PageUp) => {
                shell.publish(Event::Scroll(page))
            }
            keyboard::Key::Named(keyboard::key::Named::PageDown) => {
                shell.publish(Event::Scroll(-page))
            }
            keyboard::Key::Named(keyboard::key::Named::Home) => shell.publish(Event::Scroll(500)),
            _ => shell.publish(Event::ScrollToBottom),
        }
    } else if copy_shortcut(modified_key, modifiers) {
        if let Some(value) = terminal.selected_text() {
            clipboard.write(iced::advanced::clipboard::Kind::Standard, value);
        }
    } else if state.enabled && paste_shortcut(modified_key, modifiers) {
        publish_paste(
            shell,
            clipboard.read(iced::advanced::clipboard::Kind::Standard),
            mode,
        );
    } else if state.enabled
        && !state.ime.composing
        && let Some(bytes) = encode_key(modified_key, text, modifiers, mode)
    {
        shell.publish(Event::ClearSelection);
        publish_input(shell, bytes);
    }
    // Keep unsupported terminal keys from activating surrounding UI shortcuts.
    shell.capture_event();
}

fn publish_input(shell: &mut Shell<'_, Event>, bytes: Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    if bytes.len() > MAX_INPUT_BYTES {
        shell.publish(Event::InputError(
            "Input is too large. Send at most 64 KiB at a time.".into(),
        ));
    } else {
        shell.publish(Event::Input(bytes));
    }
}

fn publish_paste(shell: &mut Shell<'_, Event>, value: Option<String>, mode: TermMode) {
    let Some(value) = value else { return };
    match paste_bytes(&value, mode) {
        Ok(bytes) => publish_input(shell, bytes),
        Err(message) => shell.publish(Event::InputError(message.into())),
    }
}

fn paste_bytes(value: &str, mode: TermMode) -> Result<Vec<u8>, &'static str> {
    if value.len() > MAX_INPUT_BYTES {
        return Err("Clipboard text is too large. Paste at most 64 KiB at a time.");
    }
    // Match terminal paste conventions, excluding escape bytes which could end
    // bracketed paste early. This does not affect deliberate keyboard Escape.
    let value = value
        .replace("\r\n", "\n")
        .replace('\n', "\r")
        .replace('\u{1b}', "");
    let mut result = Vec::new();
    if mode.contains(TermMode::BRACKETED_PASTE) {
        result.extend_from_slice(b"\x1b[200~");
    }
    result.extend_from_slice(value.as_bytes());
    if mode.contains(TermMode::BRACKETED_PASTE) {
        result.extend_from_slice(b"\x1b[201~");
    }
    if result.len() > MAX_INPUT_BYTES {
        Err("Clipboard text exceeds the 64 KiB terminal input limit.")
    } else {
        Ok(result)
    }
}

fn character(key: &keyboard::Key, expected: &str) -> bool {
    matches!(key.as_ref(), keyboard::Key::Character(value) if value.eq_ignore_ascii_case(expected))
}
fn copy_shortcut(key: &keyboard::Key, modifiers: keyboard::Modifiers) -> bool {
    character(key, "c")
        && (modifiers.contains(keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT)
            || (cfg!(target_os = "macos") && modifiers.contains(keyboard::Modifiers::LOGO)))
}
fn paste_shortcut(key: &keyboard::Key, modifiers: keyboard::Modifiers) -> bool {
    (character(key, "v")
        && (modifiers.contains(keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT)
            || (cfg!(target_os = "macos") && modifiers.contains(keyboard::Modifiers::LOGO))))
        || (matches!(
            key.as_ref(),
            keyboard::Key::Named(keyboard::key::Named::Insert)
        ) && modifiers == keyboard::Modifiers::SHIFT)
}

/// Encode xterm-style keys; application cursor mode comes from the actual parser.
fn encode_key(
    key: &keyboard::Key,
    text: Option<&str>,
    modifiers: keyboard::Modifiers,
    mode: TermMode,
) -> Option<Vec<u8>> {
    use keyboard::key::Named;
    let shift = modifiers.contains(keyboard::Modifiers::SHIFT);
    let alt = modifiers.contains(keyboard::Modifiers::ALT);
    let control = modifiers.contains(keyboard::Modifiers::CTRL);
    let code = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(control);
    let modified = code != 1;
    let cursor = |suffix: char| {
        if modified {
            format!("\x1b[1;{code}{suffix}").into_bytes()
        } else if mode.contains(TermMode::APP_CURSOR) {
            format!("\x1bO{suffix}").into_bytes()
        } else {
            format!("\x1b[{suffix}").into_bytes()
        }
    };
    let tilde = |number: u8| {
        if modified {
            format!("\x1b[{number};{code}~").into_bytes()
        } else {
            format!("\x1b[{number}~").into_bytes()
        }
    };
    let mut bytes = match key.as_ref() {
        keyboard::Key::Named(named) => match named {
            Named::Enter => vec![b'\r'],
            Named::Backspace => vec![if control { 8 } else { 127 }],
            Named::Tab => {
                if shift {
                    b"\x1b[Z".to_vec()
                } else {
                    vec![b'\t']
                }
            }
            Named::Escape => vec![27],
            Named::ArrowUp => return Some(cursor('A')),
            Named::ArrowDown => return Some(cursor('B')),
            Named::ArrowRight => return Some(cursor('C')),
            Named::ArrowLeft => return Some(cursor('D')),
            Named::Home => return Some(cursor('H')),
            Named::End => return Some(cursor('F')),
            Named::Insert => return Some(tilde(2)),
            Named::Delete => return Some(tilde(3)),
            Named::PageUp => return Some(tilde(5)),
            Named::PageDown => return Some(tilde(6)),
            Named::F1 | Named::F2 | Named::F3 | Named::F4 => {
                let suffix = match named {
                    Named::F1 => 'P',
                    Named::F2 => 'Q',
                    Named::F3 => 'R',
                    _ => 'S',
                };
                return Some(if modified {
                    format!("\x1b[1;{code}{suffix}").into_bytes()
                } else {
                    format!("\x1bO{suffix}").into_bytes()
                });
            }
            Named::F5 => return Some(tilde(15)),
            Named::F6 => return Some(tilde(17)),
            Named::F7 => return Some(tilde(18)),
            Named::F8 => return Some(tilde(19)),
            Named::F9 => return Some(tilde(20)),
            Named::F10 => return Some(tilde(21)),
            Named::F11 => return Some(tilde(23)),
            Named::F12 => return Some(tilde(24)),
            Named::Space if control => vec![0],
            Named::Space => vec![b' '],
            _ => return None,
        },
        keyboard::Key::Character(value) => {
            if modifiers.contains(keyboard::Modifiers::LOGO) {
                return None;
            }
            if control {
                let value = value.as_bytes();
                if value.len() != 1 {
                    return None;
                }
                let byte = value[0].to_ascii_uppercase();
                match byte {
                    b'@'..=b'_' => vec![byte & 0x1f],
                    b' ' | b'2' => vec![0],
                    b'?' | b'8' => vec![127],
                    _ => return None,
                }
            } else {
                text.unwrap_or(value).as_bytes().to_vec()
            }
        }
        _ => return None,
    };
    if alt {
        bytes.insert(0, 27);
    }
    Some(bytes)
}

fn mouse_code(button: mouse::Button) -> Option<u8> {
    match button {
        mouse::Button::Left => Some(0),
        mouse::Button::Middle => Some(1),
        mouse::Button::Right => Some(2),
        _ => None,
    }
}

fn release_mouse(state: &mut ViewState, shell: &mut Shell<'_, Event>) {
    if let Some((button, id)) = state.mouse_button.take().zip(state.mouse_id.take()) {
        // A modifier or focus change must not strand a previously delivered press.
        shell.publish(Event::Mouse(MouseInput::Release {
            id,
            bytes: mouse_release(
                button,
                state.mouse_position.0,
                state.mouse_position.1,
                state.mouse_mode,
                state.mouse_modifiers,
            ),
        }));
    }
}

fn mouse_release(
    code: u8,
    row: i32,
    column: usize,
    mode: TermMode,
    modifiers: keyboard::Modifiers,
) -> Vec<u8> {
    // Legacy reporting cannot encode every column of a wide terminal. A release
    // outside its range must still release the admitted button at the boundary.
    let limit = if mode.contains(TermMode::SGR_MOUSE) {
        usize::MAX
    } else if mode.contains(TermMode::UTF8_MOUSE) {
        2014
    } else {
        222
    };
    mouse_report(
        code,
        row.max(0).min(limit.min(i32::MAX as usize) as i32),
        column.min(limit),
        false,
        mode,
        modifiers,
    )
}

fn mouse_report(
    code: u8,
    row: i32,
    column: usize,
    pressed: bool,
    mode: TermMode,
    modifiers: keyboard::Modifiers,
) -> Vec<u8> {
    let bits = 4 * u8::from(modifiers.contains(keyboard::Modifiers::SHIFT))
        + 8 * u8::from(modifiers.contains(keyboard::Modifiers::ALT))
        + 16 * u8::from(modifiers.contains(keyboard::Modifiers::CTRL));
    let x = column.saturating_add(1);
    let y = row.max(0) as usize + 1;
    if mode.contains(TermMode::SGR_MOUSE) {
        return format!(
            "\x1b[<{};{x};{y}{}",
            code + bits,
            if pressed { 'M' } else { 'm' }
        )
        .into_bytes();
    }
    let code = if pressed { code } else { 3 };
    let mut bytes = vec![27, b'[', b'M', 32 + code + bits];
    if mode.contains(TermMode::UTF8_MOUSE) {
        if x > 2015 || y > 2015 {
            return Vec::new();
        }
        for position in [x, y] {
            let Some(character) = char::from_u32((32 + position) as u32) else {
                return Vec::new();
            };
            let mut buffer = [0u8; 4];
            bytes.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
        }
    } else {
        if x > 223 || y > 223 {
            return Vec::new();
        }
        bytes.extend([32 + x as u8, 32 + y as u8]);
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dispatch_tab(state: &mut ViewState, modifiers: keyboard::Modifiers) -> (Vec<Event>, bool) {
        let terminal = Terminal::default();
        let mut clipboard = iced::advanced::clipboard::Null;
        let mut events = Vec::new();
        let mut shell = Shell::new(&mut events);
        handle_key_press(
            &terminal,
            state,
            &keyboard::Key::Named(keyboard::key::Named::Tab),
            modifiers,
            Some("\t"),
            &mut clipboard,
            &mut shell,
        );
        let captured = shell.is_event_captured();
        (events, captured)
    }

    #[test]
    fn readonly_output_tab_traverses_forward_without_losing_focus_anchor() {
        let mut state = ViewState::new(Id::new("readonly-output"), false);
        state.focus();
        let (events, captured) = dispatch_tab(&mut state, keyboard::Modifiers::empty());
        assert!(captured);
        assert!(state.is_focused());
        assert!(matches!(
            events.as_slice(),
            [Event::TraverseFocus { backward: false }]
        ));
    }

    #[test]
    fn readonly_output_shift_tab_traverses_backward_without_remote_bytes() {
        let mut state = ViewState::new(Id::new("readonly-output"), false);
        state.focus();
        let (events, captured) = dispatch_tab(&mut state, keyboard::Modifiers::SHIFT);
        assert!(captured);
        assert!(state.is_focused());
        assert!(matches!(
            events.as_slice(),
            [Event::TraverseFocus { backward: true }]
        ));
    }

    #[test]
    fn writable_terminal_tab_and_backtab_remain_remote_input() {
        let mut state = ViewState::new(Id::new("interactive-terminal"), true);
        state.focus();
        for (modifiers, expected) in [
            (keyboard::Modifiers::empty(), b"\t".as_slice()),
            (keyboard::Modifiers::SHIFT, b"\x1b[Z".as_slice()),
        ] {
            let (events, captured) = dispatch_tab(&mut state, modifiers);
            assert!(captured);
            assert!(
                matches!(events.as_slice(), [Event::ClearSelection, Event::Input(bytes)] if bytes == expected)
            );
        }
    }

    #[test]
    fn ctrl_tab_retains_traversal_in_both_output_modes() {
        for enabled in [false, true] {
            let mut state = ViewState::new(Id::new("terminal"), enabled);
            state.focus();
            for (modifiers, expected_backward) in [
                (keyboard::Modifiers::CTRL, false),
                (keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT, true),
            ] {
                let (events, captured) = dispatch_tab(&mut state, modifiers);
                assert!(captured);
                assert!(
                    matches!(events.as_slice(), [Event::TraverseFocus { backward }] if *backward == expected_backward)
                );
            }
        }
    }

    #[test]
    fn readonly_tab_does_not_capture_outside_widget_or_window_focus() {
        let mut state = ViewState::new(Id::new("readonly-output"), false);
        let (events, captured) = dispatch_tab(&mut state, keyboard::Modifiers::empty());
        assert!(!captured);
        assert!(events.is_empty());
        state.focus();
        state.window_focused = false;
        let (events, captured) = dispatch_tab(&mut state, keyboard::Modifiers::SHIFT);
        assert!(!captured);
        assert!(events.is_empty());
    }

    fn key(value: &str) -> keyboard::Key {
        keyboard::Key::Character(value.into())
    }

    #[test]
    fn control_and_unicode_input_have_exact_bytes() {
        assert_eq!(
            encode_key(
                &key("c"),
                Some("c"),
                keyboard::Modifiers::CTRL,
                TermMode::empty()
            ),
            Some(vec![3])
        );
        assert_eq!(
            encode_key(
                &key("é"),
                Some("é"),
                keyboard::Modifiers::empty(),
                TermMode::empty()
            ),
            Some("é".as_bytes().to_vec())
        );
        assert_eq!(
            encode_key(
                &key("x"),
                Some("x"),
                keyboard::Modifiers::ALT,
                TermMode::empty()
            ),
            Some(b"\x1bx".to_vec())
        );
    }
    #[test]
    fn application_cursor_mode_and_modifiers_are_preserved() {
        let up = keyboard::Key::Named(keyboard::key::Named::ArrowUp);
        assert_eq!(
            encode_key(
                &up,
                None,
                keyboard::Modifiers::empty(),
                TermMode::APP_CURSOR
            ),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key(&up, None, keyboard::Modifiers::CTRL, TermMode::APP_CURSOR),
            Some(b"\x1b[1;5A".to_vec())
        );
    }
    #[test]
    fn paste_is_normalized_framed_and_rejected_before_partial_send() {
        assert_eq!(
            paste_bytes("α\r\nbeta\n", TermMode::BRACKETED_PASTE).unwrap(),
            "\x1b[200~α\rbeta\r\x1b[201~".as_bytes()
        );
        assert!(paste_bytes(&"a".repeat(MAX_INPUT_BYTES), TermMode::BRACKETED_PASTE).is_err());
        assert_eq!(
            paste_bytes("x\x1b[201~y", TermMode::BRACKETED_PASTE).unwrap(),
            b"\x1b[200~x[201~y\x1b[201~"
        );
    }
    #[test]
    fn ime_preedit_is_not_input_and_commit_is_once() {
        let mut ime = ImeState::default();
        assert_eq!(ime.update(&input_method::Event::Opened), None);
        assert_eq!(
            ime.update(&input_method::Event::Preedit("に".into(), Some(0..3))),
            None
        );
        assert!(ime.composing);
        assert_eq!(
            ime.update(&input_method::Event::Preedit(String::new(), None)),
            None
        );
        assert!(!ime.composing);
        assert_eq!(
            ime.update(&input_method::Event::Commit("日本".into())),
            Some("日本".as_bytes().to_vec())
        );
        assert!(!ime.composing);
        ime.clear();
        assert!(!ime.opened);
    }
    #[test]
    fn disabled_or_unfocused_terminal_never_accepts_input() {
        let mut state = ViewState::new(Id::new("terminal"), true);
        assert!(!state.accepts_input());
        state.focus();
        assert!(state.accepts_input());
        state.window_focused = false;
        assert!(!state.accepts_input());
        state.window_focused = true;
        state.reconcile(&Id::new("terminal"), false);
        assert!(!state.accepts_input());
        assert!(state.interacts());
        assert!(copy_shortcut(
            &key("c"),
            keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT
        ));
        state.unfocus();
        state.focus();
        assert!(state.interacts());
        assert!(!state.accepts_input());
    }

    #[test]
    fn canceled_ime_preedit_releases_ordinary_keyboard_input() {
        let mut ime = ImeState::default();
        ime.update(&input_method::Event::Preedit("partial".into(), None));
        assert!(ime.composing);
        ime.update(&input_method::Event::Preedit(String::new(), None));
        assert!(!ime.composing);
        assert_eq!(
            encode_key(
                &key("x"),
                Some("x"),
                keyboard::Modifiers::empty(),
                TermMode::empty()
            ),
            Some(vec![b'x'])
        );
    }
    #[test]
    fn geometry_and_hit_testing_stay_in_grid() {
        let bounds = Rectangle {
            x: 10.0,
            y: 20.0,
            width: 820.0,
            height: 400.0,
        };
        assert_eq!(geometry(bounds, Size::new(8.0, 19.0)), (100, 20, 8, 19));
        assert_eq!(
            hit_cell(
                Point::new(-10.0, -10.0),
                bounds,
                Size::new(8.0, 19.0),
                (100, 20)
            ),
            (0, 0, Side::Left)
        );
        let hit = hit_cell(
            Point::new(900.0, 900.0),
            bounds,
            Size::new(8.0, 19.0),
            (100, 20),
        );
        assert_eq!((hit.0, hit.1), (19, 99));
    }
    #[test]
    fn sgr_mouse_release_and_legacy_limits_are_exact() {
        assert_eq!(
            mouse_report(
                0,
                2,
                4,
                false,
                TermMode::SGR_MOUSE,
                keyboard::Modifiers::CTRL
            ),
            b"\x1b[<16;5;3m"
        );
        assert!(
            mouse_report(
                0,
                0,
                223,
                true,
                TermMode::empty(),
                keyboard::Modifiers::empty()
            )
            .is_empty()
        );
    }

    #[test]
    fn admitted_mouse_press_releases_once_after_modifier_or_focus_change() {
        let mut state = ViewState::new(Id::new("terminal"), true);
        state.focus();
        state.mouse_button = Some(0);
        state.mouse_id = Some(7);
        state.mouse_mode = TermMode::SGR_MOUSE;
        state.mouse_position = (2, 4);
        state.modifiers = keyboard::Modifiers::SHIFT;
        state.unfocus();
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        release_mouse(&mut state, &mut shell);
        release_mouse(&mut state, &mut shell);
        assert!(
            matches!(messages.as_slice(), [Event::Mouse(MouseInput::Release {id:7, bytes})] if bytes == b"\x1b[<0;5;3m")
        );
        assert!(state.mouse_button.is_none());
    }

    #[test]
    fn hidden_view_releases_latest_admitted_position_without_duplicate_native_release() {
        let mut state = MouseInputState::default();
        let mut writes = Vec::new();
        let mut send = |bytes| {
            writes.push(bytes);
            Ok::<(), ()>(())
        };
        state
            .dispatch(
                MouseInput::Press {
                    id: 1,
                    bytes: b"press".to_vec(),
                    release: b"release-one".to_vec(),
                },
                &mut send,
            )
            .unwrap();
        state
            .dispatch(
                MouseInput::Move {
                    id: 1,
                    bytes: b"move".to_vec(),
                    release: b"release-two".to_vec(),
                },
                &mut send,
            )
            .unwrap();
        state.release(&mut send).unwrap();
        state
            .dispatch(
                MouseInput::Release {
                    id: 1,
                    bytes: b"release-two".to_vec(),
                },
                &mut send,
            )
            .unwrap();
        state.release(&mut send).unwrap();
        assert!(!state.has_held_input());
        assert_eq!(
            writes,
            [b"press".to_vec(), b"move".to_vec(), b"release-two".to_vec()]
        );
    }

    #[test]
    fn failed_release_retains_obligation_and_blocks_replacement_press() {
        let mut state = MouseInputState::default();
        let press = |id| MouseInput::Press {
            id,
            bytes: vec![id as u8],
            release: vec![id as u8 + 10],
        };
        state
            .dispatch(press(1), |_| Ok::<(), &'static str>(()))
            .unwrap();
        assert_eq!(state.dispatch(press(2), |_| Err("full")), Err("full"));
        assert!(state.has_held_input());
        let mut writes = Vec::new();
        state
            .dispatch(press(2), |bytes| {
                writes.push(bytes);
                Ok::<(), ()>(())
            })
            .unwrap();
        assert_eq!(writes, [vec![11], vec![2]]);
        state
            .release(|bytes| {
                assert_eq!(bytes, vec![12]);
                Ok::<(), ()>(())
            })
            .unwrap();
        assert!(!state.has_held_input());
        assert_eq!(state.dispatch(press(3), |_| Err("full")), Err("full"));
        assert!(!state.has_held_input());
    }

    #[test]
    fn stale_mouse_updates_cannot_release_or_replace_newer_admitted_press() {
        let mut state = MouseInputState::default();
        state
            .dispatch(
                MouseInput::Press {
                    id: 8,
                    bytes: vec![1],
                    release: vec![2],
                },
                |_| Ok::<(), ()>(()),
            )
            .unwrap();
        for input in [
            MouseInput::Move {
                id: 7,
                bytes: vec![3],
                release: vec![4],
            },
            MouseInput::Release {
                id: 7,
                bytes: vec![4],
            },
            MouseInput::Press {
                id: 8,
                bytes: vec![1],
                release: vec![2],
            },
        ] {
            state
                .dispatch(input, |_| -> Result<(), ()> {
                    panic!("stale event must not write")
                })
                .unwrap();
        }
        assert_eq!(
            state.dispatch(
                MouseInput::Move {
                    id: 8,
                    bytes: vec![5],
                    release: vec![6]
                },
                |_| Err("full")
            ),
            Err("full")
        );
        state
            .release(|bytes| {
                assert_eq!(bytes, vec![2]);
                Ok::<(), ()>(())
            })
            .unwrap();
    }

    #[test]
    fn legacy_mouse_release_remains_encodable_outside_protocol_coordinate_range() {
        let mode = TermMode::MOUSE_REPORT_CLICK;
        let release = mouse_release(0, 240, 239, mode, keyboard::Modifiers::empty());
        assert_eq!(release, vec![27, b'[', b'M', 35, 255, 255]);
        assert!(mouse_report(0, 240, 239, true, mode, keyboard::Modifiers::empty()).is_empty());
    }

    #[test]
    fn input_diagnostics_do_not_include_payload_bytes() {
        let secret = b"not-for-diagnostic-logs".to_vec();
        assert_eq!(format!("{:?}", Event::Input(secret.clone())), "Input(23)");
        let debug = format!(
            "{:?}",
            Event::Mouse(MouseInput::Press {
                id: 42,
                bytes: secret.clone(),
                release: secret
            })
        );
        assert_eq!(debug, "Mouse(Press { id: 42, bytes: 23 })");
    }
}
