//! Native, local-only saved folders. The host owns loading; no discovery or sync is initiated here.
use std::borrow::Cow;

use centeralsync_core::Result as StoreResult;
use native_ui::{
    IRect,
    app::{AppChanges, AppEvent, AppHost, Frame, WindowMetrics},
    dsl::{
        ActionId, ButtonLabelLayout,
        vertical_scroll::{ScrollCommand, VerticalScroll},
    },
    ui,
};

use crate::storage_model::SavedFolder;

pub const REFRESH: ActionId = ActionId(1);
const PREVIOUS: ActionId = ActionId(2);
const NEXT: ActionId = ActionId(3);
const FIRST_ROW: u64 = 4;
const ROW_HEIGHT: i32 = 64;

pub struct SavedFoldersScreen {
    rows: Vec<SavedFolder>,
    selected: Option<usize>,
    error: Option<String>,
    loaded_once: bool,
    metrics: WindowMetrics,
    list: VerticalScroll,
    // Old button events must not acquire a different owner after a reload.
    first_action: u64,
    next_action: u64,
}

impl Default for SavedFoldersScreen {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            selected: None,
            error: None,
            loaded_once: false,
            metrics: WindowMetrics::new(0, 0),
            list: VerticalScroll::default(),
            first_action: FIRST_ROW,
            next_action: FIRST_ROW,
        }
    }
}

struct Panes {
    title: IRect,
    refresh: IRect,
    status: IRect,
    list: IRect,
    previous: IRect,
    next: IRect,
    detail: IRect,
}

impl Panes {
    fn new(metrics: WindowMetrics) -> Self {
        let bounds = metrics.bounds();
        let (w, h) = (bounds.right, bounds.bottom);
        let pad = 20.min(w / 12).min(h / 12);
        let right = w - pad;
        let bottom = h - pad;
        let header_end = pad.saturating_add(44).min(bottom);
        let refresh_x = (right - 100).max(pad);
        let body_y = header_end.saturating_add(24).min(bottom);
        let (list_right, list_bottom, detail) = if w >= 850 {
            let split = pad + 300;
            (split, bottom, IRect::new(split + 24, body_y, right, bottom))
        } else {
            let split = body_y + ((bottom - body_y) / 2).min(164);
            (
                right,
                split,
                IRect::new(pad, split.saturating_add(16).min(bottom), right, bottom),
            )
        };
        let pager_y = (list_bottom - 40).max(body_y);
        let mid = pad + (list_right - pad) / 2;
        Self {
            title: IRect::new(pad, pad, refresh_x, header_end),
            refresh: IRect::new(refresh_x, pad, right, header_end),
            status: IRect::new(pad, header_end, right, body_y),
            list: IRect::new(pad, body_y, list_right, pager_y),
            previous: IRect::new(pad, pager_y, mid, list_bottom),
            next: IRect::new(mid, pager_y, list_right, list_bottom),
            detail,
        }
    }
}

impl SavedFoldersScreen {
    fn layout(&mut self) {
        let slot = Panes::new(self.metrics).list;
        self.list
            .layout(slot.bottom - slot.top, self.rows.len() as i32 * ROW_HEIGHT);
    }

    fn reveal(&mut self, index: usize) {
        let top = index as i32 * ROW_HEIGHT;
        self.list.reveal(top, top + ROW_HEIGHT);
    }

    fn visible(&self, slot: IRect) -> std::ops::Range<usize> {
        let start = self.list.offset() / ROW_HEIGHT;
        let height = slot.bottom - slot.top;
        let end = if height > 0 && slot.right > slot.left {
            (i64::from(self.list.offset()) + i64::from(height) + i64::from(ROW_HEIGHT - 1))
                / i64::from(ROW_HEIGHT)
        } else {
            i64::from(start)
        };
        start as usize..(end as usize).min(self.rows.len())
    }

    pub fn loaded(&mut self, result: StoreResult<Vec<SavedFolder>>) -> AppChanges {
        self.loaded_once = true;
        let rows = result.map_err(|err| err.to_string()).and_then(|rows| {
            // Check before narrowing either a geometry extent or an action id.
            if rows.len() > (i32::MAX / ROW_HEIGHT) as usize {
                return Err("Saved folder list exceeds the window's scroll range.".to_owned());
            }
            let same_order = self.rows.len() == rows.len()
                && self
                    .rows
                    .iter()
                    .zip(&rows)
                    .all(|(a, b)| a.account_id == b.account_id && a.id == b.id);
            if !same_order {
                let next = self.next_action + rows.len() as u64;
                if next > u64::from(u32::MAX) + 1 {
                    return Err("Reopen the window to reload the saved folders.".to_owned());
                }
                self.first_action = self.next_action;
                self.next_action = next;
            }
            Ok(rows)
        });
        match rows {
            Ok(rows) => {
                let old = self.selected.and_then(|i| self.rows.get(i));
                let selected = old
                    .and_then(|old| {
                        rows.iter()
                            .position(|r| r.id == old.id && r.account_id == old.account_id)
                    })
                    .or_else(|| (!rows.is_empty()).then_some(0));
                let show = self.selected != selected;
                self.rows = rows;
                self.selected = selected;
                self.error = None;
                self.layout();
                if show && let Some(index) = selected {
                    self.reveal(index);
                }
            }
            Err(error) => {
                self.rows = Vec::new();
                self.selected = None;
                self.error = Some(error);
                self.list = VerticalScroll::default();
            }
        }
        AppChanges::ALL
    }

    pub fn update(&mut self, event: AppEvent) -> AppChanges {
        let movement = match event {
            AppEvent::Opened(metrics) | AppEvent::Resized(metrics) => {
                self.metrics = metrics;
                self.layout();
                return AppChanges::LAYOUT;
            }
            AppEvent::Closed => {
                *self = Self::default();
                return AppChanges::NONE;
            }
            AppEvent::Action(PREVIOUS) => ScrollCommand::PageUp,
            AppEvent::Action(NEXT) => ScrollCommand::PageDown,
            AppEvent::Scroll { command, position } => {
                let r = Panes::new(self.metrics).list;
                if position.is_some_and(|p| {
                    p.x < r.left || p.x >= r.right || p.y < r.top || p.y >= r.bottom
                }) {
                    return AppChanges::NONE;
                }
                command
            }
            AppEvent::Action(ActionId(id)) => {
                let Some(index) = u64::from(id)
                    .checked_sub(self.first_action)
                    .and_then(|n| usize::try_from(n).ok())
                else {
                    return AppChanges::NONE;
                };
                if !self.visible(Panes::new(self.metrics).list).contains(&index)
                    || self.selected == Some(index)
                {
                    return AppChanges::NONE;
                }
                self.selected = Some(index);
                self.reveal(index);
                return AppChanges::ALL;
            }
            _ => return AppChanges::NONE,
        };
        if self.list.scroll(movement) {
            AppChanges::ALL
        } else {
            AppChanges::NONE
        }
    }
}

// GTK labels reject embedded NUL; do not rewrite the stored name, path, id or diagnostic.
fn display(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', "␀"))
    } else {
        Cow::Borrowed(text)
    }
}

pub fn view<H: AppHost>(state: &SavedFoldersScreen, frame: Frame<'_, H>) -> Result<(), H::Error> {
    let bounds = frame.metrics().bounds();
    let pane = Panes::new(frame.metrics());
    let range = state.visible(pane.list);
    let labels: Vec<_> = range
        .clone()
        .map(|index| {
            let row = &state.rows[index];
            let marker = if state.selected == Some(index) {
                "Selected · "
            } else {
                ""
            };
            let status = if row.enabled { "Enabled" } else { "Paused" };
            format!("{marker}{}\n{status} · {}", display(&row.name), row.mode)
        })
        .collect();
    let width = pane.list.right - pane.list.left;
    let buttons: Vec<_> = range
        .zip(&labels)
        .map(|(index, label)| {
            let top = index as i32 * ROW_HEIGHT - state.list.offset();
            let rect = IRect::new(0, top, width, top + ROW_HEIGHT);
            let action = ActionId((state.first_action + index as u64) as u32);
            ui!(button(
                rect,
                None,
                label,
                action,
                true,
                ButtonLabelLayout::Wrap
            ))
        })
        .collect();

    let summary = match (&state.error, state.rows.len()) {
        (Some(_), _) => "Could not load saved folders".into(),
        (None, _) if !state.loaded_once => "Loading saved folders…".into(),
        (None, 0) => "No saved folders".into(),
        (None, 1) => "1 saved folder".into(),
        (None, n) => format!("{n} saved folders"),
    };
    let detail = if let Some(err) = &state.error {
        display(err)
    } else if let Some(row) = state.selected.and_then(|i| state.rows.get(i)) {
        let last = row.last_sync_ms.map_or_else(
            || "Not synced yet".into(),
            |ms| format!("{ms} ms since Unix epoch"),
        );
        Cow::Owned(format!(
            "{}\n{}\n\nSaved account: {}\nSpace ID: {}\nMode: {}\nLast sync: {last}\nPreserved copies: {}",
            display(&row.name),
            display(&row.local_root.to_string_lossy()),
            display(row.account_id.as_deref().unwrap_or("not confirmed")),
            display(&row.id),
            row.mode,
            row.preserved_copy_count
        ))
    } else {
        Cow::Borrowed("")
    };
    let children = [
        ui!(text(pane.title, None, "CenteralSync")),
        ui!(button(pane.refresh, None, "Refresh", REFRESH, true)),
        ui!(text(pane.status, None, &summary)),
        ui!(frame(pane.list, None, &buttons)),
        ui!(button(
            pane.previous,
            None,
            "Previous folders",
            PREVIOUS,
            state.list.offset() > 0
        )),
        ui!(button(
            pane.next,
            None,
            "Next folders",
            NEXT,
            state.list.offset() < state.list.max_offset()
        )),
        ui!(text(pane.detail, None, detail.as_ref())),
    ];
    frame.present(&ui!(frame(bounds, None, &children)))
}
