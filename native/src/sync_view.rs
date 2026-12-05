//! Native, local-only saved folders. The host owns loading; no discovery or sync is initiated here.
use std::{borrow::Cow, fmt::Write as _, time::SystemTime};

use native_ui::{
    IRect,
    app::{AppChanges, AppEvent, AppHost, Frame, WindowMetrics},
    dsl::{
        ActionId, ButtonLabelLayout,
        vertical_scroll::{ScrollCommand, VerticalScroll},
    },
    ui,
};

use crate::{android_saved_catalog::AndroidSavedFolder, storage_model::SavedFolder};

pub const REFRESH: ActionId = ActionId(1);
const PREVIOUS: ActionId = ActionId(2);
const NEXT: ActionId = ActionId(3);
const FIRST_ROW: u64 = 4;
const ROW_HEIGHT: i32 = 64;

// Own the host's snapshot without projecting (or cloning) a second row list.
// Android stores literal tree URIs; only desktop rows contain local paths.
enum Catalog {
    Desktop(Vec<SavedFolder>),
    Android(Option<Vec<AndroidSavedFolder>>),
}

impl Catalog {
    fn len(&self) -> usize {
        match self {
            Self::Desktop(rows) => rows.len(),
            Self::Android(rows) => rows.as_ref().map_or(0, Vec::len),
        }
    }

    fn label(&self, index: usize, selected: bool) -> String {
        let (name, enabled, mode) = match self {
            Self::Desktop(rows) => {
                let row = &rows[index];
                (row.name.as_str(), row.enabled, row.mode)
            }
            Self::Android(Some(rows)) => {
                let row = &rows[index];
                (android_folder_title(&row.name), row.enabled, row.mode)
            }
            Self::Android(None) => unreachable!("missing catalog has no visible rows"),
        };
        let marker = if selected { "Selected · " } else { "" };
        let status = if enabled { "Enabled" } else { "Paused" };
        format!("{marker}{}\n{status} · {mode}", display(name))
    }
}

pub struct SavedFoldersScreen {
    rows: Catalog,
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
            rows: Catalog::Desktop(Vec::new()),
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

    fn reserve_rows(&mut self, len: usize, keep_actions: bool) -> Result<(), String> {
        if len > (i32::MAX / ROW_HEIGHT) as usize {
            return Err("Saved folder list exceeds the window's scroll range.".into());
        }
        if !keep_actions {
            let next = self.next_action + len as u64;
            if next > u64::from(u32::MAX) + 1 {
                return Err("Reopen the window to reload the saved folders.".into());
            }
            self.first_action = self.next_action;
            self.next_action = next;
        }
        Ok(())
    }

    fn accept(&mut self, rows: Catalog, selected: Option<usize>) {
        let moved = self.selected != selected;
        self.rows = rows;
        self.selected = selected;
        self.error = None;
        self.layout();
        if moved && let Some(index) = selected {
            self.reveal(index);
        }
    }

    #[cfg(not(target_os = "android"))]
    pub fn loaded(&mut self, result: centeralsync_core::Result<Vec<SavedFolder>>) -> AppChanges {
        self.loaded_once = true;
        let result = result.map_err(|err| err.to_string()).and_then(|rows| {
            let old = match &self.rows {
                Catalog::Desktop(old) => old.as_slice(),
                Catalog::Android(_) => &[],
            };
            let same_order = old.len() == rows.len()
                && old
                    .iter()
                    .zip(&rows)
                    .all(|(a, b)| a.account_id == b.account_id && a.id == b.id);
            let selected = self
                .selected
                .and_then(|i| old.get(i))
                .and_then(|old| {
                    rows.iter()
                        .position(|r| r.id == old.id && r.account_id == old.account_id)
                })
                .or_else(|| (!rows.is_empty()).then_some(0));
            self.reserve_rows(rows.len(), same_order)?;
            self.accept(Catalog::Desktop(rows), selected);
            Ok(())
        });
        if let Err(err) = result {
            self.rows = Catalog::Desktop(Vec::new());
            self.selected = None;
            self.error = Some(err);
            self.list = VerticalScroll::default();
        }
        AppChanges::ALL
    }

    /// Apply one completed read of this activity's private "sync"/"sets" preference.
    /// A failed read is not an empty catalog. Keep only this source's last good
    /// snapshot for inspection, never as a source of live folder actions.
    pub fn loaded_android(
        &mut self,
        result: Result<Option<Vec<AndroidSavedFolder>>, String>,
    ) -> AppChanges {
        self.loaded_once = true;
        let result = result.and_then(|rows| {
            let new = rows.as_deref().unwrap_or_default();
            self.reserve_rows(new.len(), false)?;
            let selected = match &self.rows {
                Catalog::Android(Some(old)) if !old.is_empty() => self
                    .selected
                    .and_then(|index| android_selection(old, index, new)),
                _ => (!new.is_empty()).then_some(0),
            };
            self.accept(Catalog::Android(rows), selected);
            Ok(())
        });
        if let Err(err) = result {
            if !matches!(self.rows, Catalog::Android(_)) {
                self.rows = Catalog::Android(None);
                self.selected = None;
                self.list = VerticalScroll::default();
            }
            self.error = Some(err);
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
            AppEvent::Action(_) | AppEvent::Scroll { .. } if self.error.is_some() => {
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

// Account metadata may change; neither a duplicate old ID nor a duplicate
// incoming ID identifies the selected folder. Do not drop either saved row.
fn android_selection(
    old: &[AndroidSavedFolder],
    index: usize,
    new: &[AndroidSavedFolder],
) -> Option<usize> {
    let id = &old.get(index)?.id;
    if old
        .iter()
        .enumerate()
        .any(|(i, r)| i != index && &r.id == id)
    {
        return None;
    }
    let mut matches = new.iter().enumerate().filter(|(_, r)| &r.id == id);
    match matches.next() {
        None => (!new.is_empty()).then_some(0),
        Some((i, _)) => matches.next().is_none().then_some(i),
    }
}

// SyncWorkspace.bindFolder uses Kotlin/JVM ifBlank: Character.isWhitespace or
// isSpaceChar (all Zs/Zl/Zp, plus the Java whitespace controls). Unlike Rust trim,
// U+001C..U+001F are blank and U+0085 is not. Never trim or rename the saved row.
fn android_folder_title(name: &str) -> &str {
    if name.chars().all(|c| {
        matches!(c,
            '\t'..='\r' | '\u{1c}'..=' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}'..='\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
        )
    }) {
        "Unnamed folder"
    } else {
        name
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

/// The desktop host supports explicit wrapping for the full saved-folder label.
pub fn view<H: AppHost>(state: &SavedFoldersScreen, frame: Frame<'_, H>) -> Result<(), H::Error> {
    view_with_row_layout(state, frame, ButtonLabelLayout::Wrap)
}

/// Android mounts stock buttons and accepts only their platform label layout.
pub fn view_android<H: AppHost>(
    state: &SavedFoldersScreen,
    frame: Frame<'_, H>,
) -> Result<(), H::Error> {
    view_with_row_layout(state, frame, ButtonLabelLayout::PlatformDefault)
}

fn view_with_row_layout<H: AppHost>(
    state: &SavedFoldersScreen,
    frame: Frame<'_, H>,
    row_layout: ButtonLabelLayout,
) -> Result<(), H::Error> {
    let bounds = frame.metrics().bounds();
    let pane = Panes::new(frame.metrics());
    let range = state.visible(pane.list);
    let labels: Vec<_> = range
        .clone()
        .map(|index| state.rows.label(index, state.selected == Some(index)))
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
                state.error.is_none(),
                row_layout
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
    let detail = match (&state.rows, state.error.as_deref()) {
        (Catalog::Desktop(_), Some(err)) => display(err),
        (Catalog::Desktop(rows), None) => state
            .selected
            .and_then(|i| rows.get(i))
            .map_or(Cow::Borrowed(""), |row| Cow::Owned(desktop_detail(row))),
        (Catalog::Android(rows), error) => {
            let selected = state.selected.and_then(|i| rows.as_deref()?.get(i));
            let mut out = String::new();
            if let Some(err) = error {
                let _ = write!(out, "Use Refresh to retry.\n{}", display(err));
                if rows.as_ref().is_some_and(|rows| !rows.is_empty()) {
                    out.push_str("\nShowing last saved folders (read-only).");
                }
            }
            if let Some(row) = selected {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                android_detail(&mut out, row);
            } else if error.is_none() {
                out.push_str(match rows {
                    None => {
                        "No folders have been saved on this device. Use Refresh to check again."
                    }
                    Some(rows) if rows.is_empty() => {
                        "The saved folder list is empty. Use Refresh to check again."
                    }
                    Some(_) => "Select a folder to see its details.",
                });
            }
            Cow::Owned(out)
        }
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
            state.error.is_none() && state.list.offset() > 0
        )),
        ui!(button(
            pane.next,
            None,
            "Next folders",
            NEXT,
            state.error.is_none() && state.list.offset() < state.list.max_offset()
        )),
        ui!(text(pane.detail, None, detail.as_ref())),
    ];
    frame.present(&ui!(frame(bounds, None, &children)))
}

fn desktop_detail(row: &SavedFolder) -> String {
    let last = row.last_sync_ms.map_or_else(
        || "Not synced yet".into(),
        |ms| format!("{ms} ms since Unix epoch"),
    );
    format!(
        "{}\n{}\n\nSaved account: {}\nSpace ID: {}\nMode: {}\nLast sync: {last}\nPreserved copies: {}",
        display(&row.name),
        display(&row.local_root.to_string_lossy()),
        display(row.account_id.as_deref().unwrap_or("not confirmed")),
        display(&row.id),
        row.mode,
        row.preserved_copy_count
    )
}

// Render the saved facts, not current account, access grants or sync activity.
fn android_detail(out: &mut String, row: &AndroidSavedFolder) {
    let _ = write!(
        out,
        "{}\nFolder URI: {}\nSpace ID: {}\nSaved account: {}\nMode: {}",
        display(android_folder_title(&row.name)),
        display(&row.tree_uri),
        display(&row.id),
        display(row.account_id.as_deref().unwrap_or("not confirmed")),
        row.mode
    );
    if row.resource_creation_pending {
        out.push_str("\nResource creation pending");
    }
    if !row.group_ids.is_empty() {
        out.push_str("\nSaved groups: ");
        for (i, group) in row.group_ids.iter().enumerate() {
            if i != 0 {
                out.push_str(", ");
            }
            out.push_str(&display(group));
        }
    }
    let has_conflicts = row.last_conflict_count > 0 && row.last_conflict_ms > 0;
    if row.last_sync_ms <= 0 {
        out.push_str("\nNo sync recorded");
    }
    if row.last_sync_ms > 0 || has_conflicts {
        let now_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i128;
        if row.last_sync_ms > 0 {
            out.push_str("\nLast sync activity: ");
            write_age(out, now_ms - i128::from(row.last_sync_ms));
        }
        if has_conflicts {
            out.push_str("\nLast conflict resolution: ");
            write_age(out, now_ms - i128::from(row.last_conflict_ms));
            let noun = if row.last_conflict_count == 1 {
                "conflict"
            } else {
                "conflicts"
            };
            let _ = write!(
                out,
                "\n{} {noun} resolved automatically.",
                row.last_conflict_count
            );
        }
    }
}

fn write_age(out: &mut String, elapsed_ms: i128) {
    let seconds = elapsed_ms.unsigned_abs() / 1000;
    let (value, unit) = match seconds {
        0..=10 => {
            out.push_str("Just now");
            return;
        }
        11..=59 => (seconds, "s"),
        60..=3599 => (seconds / 60, "m"),
        3600..=86399 => (seconds / 3600, "h"),
        _ => (seconds / 86400, "d"),
    };
    if elapsed_ms < 0 {
        let _ = write!(out, "in {value}{unit}");
    } else {
        let _ = write!(out, "{value}{unit} ago");
    }
}
