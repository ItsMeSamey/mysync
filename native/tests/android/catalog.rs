// SPDX-License-Identifier: GPL-3.0-only

use super::Presented;
use centeralsync_native_screen::{
    android_saved_catalog::decode_saved_catalog,
    sync_view::{REFRESH, SavedFoldersScreen, view_android},
};
use native_ui::{
    app::{App, AppChanges, AppEvent, WindowMetrics},
    dsl::ButtonLabelLayout,
};
use serde_json::{Value, json};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const URI: &str = "content://fixture.documents/tree/primary%3AReceipts%2f2026%2520Q4";

fn folder(id: &str, name: &str) -> Value {
    json!({ "id": id, "name": name, "tree_uri": URI })
}

// Supply just the preference completions; use the production decoder, screen
// reducer, action IDs and declarations, not an Android or filesystem simulator.
fn reads<const N: usize>(
    values: [Option<String>; N],
) -> impl FnMut(&mut SavedFoldersScreen, AppEvent) -> AppChanges {
    let mut values = values.into_iter();
    move |screen, event| {
        let changes = screen.update(event);
        if matches!(event, AppEvent::Opened(_) | AppEvent::Action(REFRESH)) {
            let value = values.next().expect("unexpected preference read");
            let result = decode_saved_catalog(value.as_deref()).map_err(|e| e.to_string());
            changes | screen.loaded_android(result)
        } else {
            changes
        }
    }
}

fn detail(ui: &Presented) -> &str {
    ui.text.last().expect("detail declaration")
}

fn assert_stock_buttons(ui: &Presented) {
    assert!(!ui.button_layouts.is_empty());
    for (label, layout) in &ui.button_layouts {
        assert_eq!(*layout, ButtonLabelLayout::PlatformDefault, "{label:?}");
    }
}

#[test]
fn android_folder_titles_follow_kotlin_if_blank_without_losing_the_selected_record() {
    const FIRST_URI: &str = "content://fixture.documents/tree/Research";
    // NBSP, figure/narrow spaces and Java's four information separators are blank.
    // NEL, ZERO WIDTH SPACE and NUL are not; the normal display escape still applies.
    for (stored, title) in [
        ("", "Unnamed folder"),
        (" \t\r\n", "Unnamed folder"),
        ("\u{a0}\u{2007}\u{202f}", "Unnamed folder"),
        ("\u{1c}\u{1d}\u{1e}\u{1f}", "Unnamed folder"),
        ("\u{85}", "\u{85}"),
        ("\u{200b}", "\u{200b}"),
        ("  📁  ", "  📁  "),
        ("\0", "␀"),
    ] {
        let value = json!([
            {"id": A, "name": "Research", "tree_uri": FIRST_URI},
            {"id": B, "name": stored, "tree_uri": URI, "enabled": false, "mode": "receive_only"},
        ])
        .to_string();
        let decoded = decode_saved_catalog(Some(&value)).unwrap().unwrap();
        assert_eq!(decoded[1].name, stored);
        let mut app = App::new(
            SavedFoldersScreen::default(),
            reads([Some(value)]),
            view_android::<Presented>,
        );
        let mut ui = Presented::default();
        app.open(WindowMetrics::new(960, 520), &mut ui).unwrap();
        ui.button("Selected · Research\nEnabled · Send and receive");
        assert!(detail(&ui).starts_with(&format!(
            "Research\nFolder URI: {FIRST_URI}\nSpace ID: {A}\n"
        )));
        let row = format!("{title}\nPaused · Receive only");
        app.action(ui.button(&row).0, &mut ui).unwrap();
        ui.button(&format!("Selected · {row}"));
        assert!(detail(&ui).starts_with(&format!("{title}\nFolder URI: {URI}\nSpace ID: {B}\n")));
    }

    // An absent name is corrupt, not a blank name that can be displayed.
    let missing = json!([{"id": B, "tree_uri": URI}]).to_string();
    let mut app = App::new(
        SavedFoldersScreen::default(),
        reads([Some(missing)]),
        view_android::<Presented>,
    );
    let mut ui = Presented::default();
    app.open(WindowMetrics::new(960, 520), &mut ui).unwrap();
    ui.summary("Could not load saved folders");
    assert!(detail(&ui).contains("Missing saved folder field name"));
    assert_eq!(ui.buttons.len(), 1);
    assert_eq!(ui.button("Refresh").0, REFRESH);
}

#[test]
fn catalog_refresh_keeps_read_only_selection_then_reissues_same_order_actions() {
    let a = json!({"id": A, "name": "Photos", "tree_uri": "content://fixture/tree/Camera",
        "last_sync_ms": -10, "last_conflict_count": 3, "last_conflict_ms": -1});
    let mut b = json!({"id": B, "name": "Receipts", "tree_uri": URI, "mode": "receive_only",
        "enabled": false, "group_ids": ["z", "a", "z"], "resource_creation_pending": true,
        "last_sync_ms": 123456789, "last_conflict_ms": 123456790, "last_conflict_count": 2});
    let opened = json!([a, b]).to_string();
    // Same saved folder, different index, name and account label.
    b["name"] = json!("Filed");
    b["account_id"] = json!("cd".repeat(32));
    let current = json!([b, a]).to_string();
    let bad = json!([a, {"id": B, "name": "Incomplete"}]).to_string();
    let mut app = App::new(
        SavedFoldersScreen::default(),
        reads([
            Some(opened),
            Some(current.clone()),
            Some(bad),
            Some(current),
            None,
            Some("[]".into()),
        ]),
        view_android::<Presented>,
    );
    let mut ui = Presented::default();
    app.open(WindowMetrics::new(960, 520), &mut ui).unwrap();
    ui.summary("2 saved folders");
    assert_stock_buttons(&ui);
    assert!(detail(&ui).contains("No sync recorded"));
    assert!(!detail(&ui).contains("Last conflict resolution"));
    app.action(ui.button("Receipts\nPaused · Receive only").0, &mut ui)
        .unwrap();
    let refresh = ui.button("Refresh").0;
    app.action(refresh, &mut ui).unwrap();
    ui.button("Selected · Filed\nPaused · Receive only");
    for line in [
        format!("Folder URI: {URI}"),
        format!("Space ID: {B}"),
        format!("Saved account: {}", "cd".repeat(32)),
        "Saved groups: z, a".into(),
        "Resource creation pending".into(),
        "2 conflicts resolved automatically.".into(),
    ] {
        assert!(detail(&ui).lines().any(|s| s == line), "missing {line}");
    }
    for label in ["Last sync activity: ", "Last conflict resolution: "] {
        assert!(detail(&ui).lines().any(|line| {
            line.strip_prefix(label)
                .is_some_and(|time| !time.is_empty())
        }));
    }
    assert!(!detail(&ui).contains("Preserved copies"));
    let photos = "Photos\nEnabled · Send and receive";
    let old_action = ui.button(photos).0;
    app.action(refresh, &mut ui).unwrap();
    ui.summary("Could not load saved folders");
    assert_stock_buttons(&ui);
    assert!(detail(&ui).contains("Missing saved folder field tree_uri"));
    assert!(detail(&ui).contains("Use Refresh to retry."));
    assert!(detail(&ui).contains("Showing last saved folders (read-only)."));
    assert!(ui.disabled.iter().any(|s| s == photos));
    assert!(
        ui.disabled
            .iter()
            .any(|s| s == "Selected · Filed\nPaused · Receive only")
    );
    assert_eq!(ui.buttons.len(), 1);
    ui.button("Refresh");
    app.action(old_action, &mut ui).unwrap();
    assert!(detail(&ui).contains(&format!("Space ID: {B}")));

    app.action(refresh, &mut ui).unwrap();
    ui.summary("2 saved folders");
    ui.button("Selected · Filed\nPaused · Receive only");
    assert_stock_buttons(&ui);
    let new_action = ui.button(photos).0;
    assert_ne!(old_action, new_action);
    app.action(old_action, &mut ui).unwrap();
    ui.button("Selected · Filed\nPaused · Receive only");
    app.action(new_action, &mut ui).unwrap();
    ui.button("Selected · Photos\nEnabled · Send and receive");

    app.action(refresh, &mut ui).unwrap();
    ui.summary("No saved folders");
    assert!(detail(&ui).starts_with("No folders have been saved on this device."));
    app.action(refresh, &mut ui).unwrap();
    ui.summary("No saved folders");
    assert!(detail(&ui).starts_with("The saved folder list is empty."));
}

#[test]
fn duplicate_ids_in_either_snapshot_clear_selection_without_dropping_rows() {
    let head = folder(B, "First B");
    let tail = folder(B, "Second B");
    let a = folder(A, "Unique A");
    let dup = json!([head, a, tail]).to_string();
    let unique = json!([head, a]).to_string();
    let mut app = App::new(
        SavedFoldersScreen::default(),
        reads([
            Some(dup.clone()),
            Some(unique),
            Some(dup.clone()),
            Some(dup),
            Some(json!([head]).to_string()),
        ]),
        view_android::<Presented>,
    );
    let mut ui = Presented::default();
    app.open(WindowMetrics::new(960, 520), &mut ui).unwrap();
    let refresh = ui.button("Refresh").0;
    let second = "Second B\nEnabled · Send and receive";
    let first = "First B\nEnabled · Send and receive";
    let pick_second = ui.button(second).0;
    app.action(pick_second, &mut ui).unwrap();
    assert!(detail(&ui).starts_with("Second B\n"));
    app.action(refresh, &mut ui).unwrap(); // B used to be ambiguous, now unique.
    ui.summary("2 saved folders");
    let no_selection = "Select a folder to see its details.";
    assert_eq!(detail(&ui), no_selection);
    let pick_first = ui.button(first).0;
    app.action(pick_first, &mut ui).unwrap();
    assert!(detail(&ui).starts_with("First B\n"));

    app.action(refresh, &mut ui).unwrap(); // B used to be unique, now ambiguous.
    ui.summary("3 saved folders");
    assert_eq!(detail(&ui), no_selection);
    app.action(pick_first, &mut ui).unwrap();
    assert_eq!(detail(&ui), no_selection);
    app.action(pick_second, &mut ui).unwrap();
    assert_eq!(detail(&ui), no_selection);
    ui.button(first);
    let last_second = ui.button(second).0;
    app.action(last_second, &mut ui).unwrap();
    assert!(detail(&ui).starts_with("Second B\n"));
    app.action(refresh, &mut ui).unwrap(); // Same [B, A, B].
    app.action(last_second, &mut ui).unwrap();
    assert_eq!(detail(&ui), no_selection);
    app.action(ui.button("Unique A\nEnabled · Send and receive").0, &mut ui)
        .unwrap();
    app.action(refresh, &mut ui).unwrap(); // Unique A was removed, not ambiguous.
    ui.summary("1 saved folder");
    assert!(detail(&ui).starts_with("First B\n"));
}

#[cfg(not(target_os = "android"))]
#[test]
fn android_read_error_cannot_present_a_desktop_snapshot_as_last_good() {
    use centeralsync_core::SyncMode;
    use centeralsync_native_screen::storage_model::SavedFolder;

    let mut screen = SavedFoldersScreen::default();
    screen.loaded(Ok(vec![SavedFolder {
        id: A.into(),
        account_id: None,
        name: "Desktop only".into(),
        local_root: "/fixture/desktop".into(),
        mode: SyncMode::SendOnly,
        enabled: true,
        last_sync_ms: None,
        preserved_copy_count: 7,
    }]));
    let mut app = App::new(
        screen,
        reads([Some("{}".into())]),
        view_android::<Presented>,
    );
    let mut ui = Presented::default();
    app.open(WindowMetrics::new(960, 520), &mut ui).unwrap();
    ui.summary("Could not load saved folders");
    assert_eq!(ui.buttons.len(), 1);
    ui.button("Refresh");
    assert!(
        !ui.disabled
            .iter()
            .any(|label| label.contains("Desktop only"))
    );
    assert!(detail(&ui).contains("expected a folder list"));
    assert!(!detail(&ui).contains("Showing last saved folders"));
    assert!(!detail(&ui).contains("/fixture/desktop"));
}
