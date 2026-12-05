// SPDX-License-Identifier: GPL-3.0-only

#[path = "android/catalog.rs"]
mod android_catalog;

#[cfg(not(target_os = "android"))]
use centeralsync_core::{SyncEngine, SyncMode, SyncSet};
#[cfg(not(target_os = "android"))]
use centeralsync_native_screen::{
    storage_model::{SavedFolder, load_saved_folders},
    sync_view::{SavedFoldersScreen, view},
    update_at,
};
#[cfg(not(target_os = "android"))]
use native_ui::app::{App, WindowMetrics};
use native_ui::{
    IRect,
    app::AppHost,
    dsl::{ActionId, ButtonLabelLayout, Content, KeyboardFocus, Node},
};
#[cfg(not(target_os = "android"))]
use sha2::{Digest, Sha256};
use std::convert::Infallible;
#[cfg(not(target_os = "android"))]
use std::{fs, io::ErrorKind, path::Path};

// Observe the declarations that the real App hands to its host. Focus stops
// carry the library's clipped bounds and actions for visible, enabled buttons.
#[derive(Default)]
struct Presented {
    text: Vec<String>,
    disabled: Vec<String>,
    button_layouts: Vec<(String, ButtonLabelLayout)>,
    buttons: Vec<(String, ActionId, IRect)>,
}

impl AppHost for Presented {
    type Error = Infallible;

    fn present(&mut self, root: &Node<'_>) -> Result<(), Infallible> {
        fn collect(node: &Node<'_>, ui: &mut Presented) {
            match &node.content {
                Content::Text { text } => ui.text.push((*text).to_owned()),
                Content::Button {
                    label,
                    enabled,
                    label_layout,
                    ..
                } => {
                    ui.button_layouts.push(((*label).to_owned(), *label_layout));
                    if !*enabled {
                        ui.disabled.push((*label).to_owned());
                    }
                }
                Content::Frame { children } => {
                    for child in *children {
                        collect(child, ui);
                    }
                }
                _ => {}
            }
        }
        self.text.clear();
        self.disabled.clear();
        self.button_layouts.clear();
        collect(root, self);
        self.buttons.clear();
        for stop in KeyboardFocus::new(root, root.bounds).stops() {
            if let Content::Button { label, .. } = &stop.node().content {
                self.buttons
                    .push(((*label).to_owned(), stop.action(), stop.bounds()));
            }
        }
        Ok(())
    }
}

impl Presented {
    fn button(&self, label: &str) -> (ActionId, IRect) {
        let mut hits = self.buttons.iter().filter(|(name, _, _)| name == label);
        let (_, action, bounds) = hits
            .next()
            .unwrap_or_else(|| panic!("missing enabled {label}"));
        assert!(hits.next().is_none(), "duplicate enabled {label}");
        (*action, *bounds)
    }

    fn summary(&self, expected: &str) {
        assert!(
            self.text.iter().any(|s| s == expected),
            "missing {expected}: {:?}",
            self.text
        );
    }

    #[cfg(not(target_os = "android"))]
    fn selected(&self, set: &SyncSet) {
        let space = format!("Space ID: {}", set.id);
        let path = set.local_root.to_string_lossy();
        assert!(
            self.text.iter().any(|s| {
                s.lines().next() == Some(set.name.as_str())
                    && s.lines().any(|line| line == "Saved account: not confirmed")
                    && s.lines().any(|line| line == space)
                    && s.lines().any(|line| line == path.as_ref())
            }),
            "missing details for {}",
            set.name
        );
    }
}

#[cfg(not(target_os = "android"))]
fn save(store: &Path, name: &str, root: &Path, mode: SyncMode) -> SyncSet {
    let set = SyncEngine::open(store.to_owned())
        .unwrap()
        .with_existing_attachment_roots()
        .add_set_with_mode(name, root.to_owned(), vec![], mode)
        .unwrap();
    assert!(set.enabled && set.account_id.is_none() && set.resource_creation_pending);
    set
}

#[cfg(not(target_os = "android"))]
fn digest(path: &Path) -> [u8; 32] {
    Sha256::digest(fs::read(path).unwrap()).into()
}

#[cfg(not(target_os = "android"))]
#[test]
fn refresh_reads_external_offline_save_then_reports_and_recovers_missing_config() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    let store = base.join("store");
    let config = store.join("config.json");
    let journal = store.join("state/pending-creations.json");
    let photos = base.join("photos");
    let receipts = base.join("receipts");
    fs::create_dir(&photos).unwrap();
    fs::create_dir(&receipts).unwrap();
    let first_file = photos.join("original.bin");
    let second_file = receipts.join("original.bin");
    fs::write(&first_file, b"owned photo\0\xff").unwrap();
    fs::write(&second_file, b"owned receipt\n").unwrap();
    let user_digests = [digest(&first_file), digest(&second_file)];
    let first = save(&store, "Photos", &photos, SyncMode::SendOnly);
    let first_intent = digest(&journal);

    let mut app = App::new(
        SavedFoldersScreen::default(),
        |screen: &mut SavedFoldersScreen, event| update_at(screen, event, &store),
        view::<Presented>,
    );
    let mut ui = Presented::default();
    let wide = WindowMetrics::new(960, 520);
    app.open(wide, &mut ui).unwrap();
    ui.summary("1 saved folder");
    ui.selected(&first);
    let first_label = "Selected · Photos\nEnabled · Send only";
    let (old_photos, first_bounds) = ui.button(first_label);
    assert!(
        ui.button_layouts
            .iter()
            .any(|(label, layout)| { label == first_label && *layout == ButtonLabelLayout::Wrap }),
        "GTK/desktop rows keep explicit wrapping"
    );
    assert_eq!(
        first_bounds.height(),
        64,
        "the opening frame must show the full Photos row"
    );
    assert!(
        !ui.buttons
            .iter()
            .any(|(label, _, _)| label == "Next folders"),
        "one row fits the opening viewport without forward paging"
    );
    assert_eq!(digest(&journal), first_intent);

    let second = save(&store, "Receipts", &receipts, SyncMode::SendReceive);
    assert_ne!(first.id, second.id);
    let ids = fs::read(&journal).unwrap();
    for set in [&first, &second] {
        assert!(
            ids.windows(set.id.len())
                .any(|part| part == set.id.as_bytes())
        );
    }
    let intent: [u8; 32] = Sha256::digest(&ids).into();
    let config_digest = digest(&config);
    let unchanged = || {
        assert_eq!(digest(&journal), intent);
        assert_eq!([digest(&first_file), digest(&second_file)], user_digests);
    };
    ui.summary("1 saved folder");
    app.action(ui.button("Refresh").0, &mut ui).unwrap();
    ui.summary("2 saved folders");
    ui.selected(&first);
    let second_label = "Receipts\nEnabled · Send and receive";
    let (_, full) = ui.button(second_label);
    app.resize(WindowMetrics::new(960, 244), &mut ui).unwrap();
    let (_, clipped) = ui.button(second_label);
    let (next, pager) = ui.button("Next folders");
    assert!(clipped.height() > 0 && clipped.height() < full.height());
    assert!(clipped.bottom <= pager.top);
    app.action(next, &mut ui).unwrap();
    let (select_second, revealed) = ui.button(second_label);
    assert_eq!(revealed.height(), full.height());
    app.action(select_second, &mut ui).unwrap();
    ui.selected(&second);
    app.action(old_photos, &mut ui).unwrap();
    ui.selected(&second);
    unchanged();

    let held = base.join("held-config.json");
    fs::rename(&config, &held).unwrap();
    app.action(ui.button("Refresh").0, &mut ui).unwrap();
    ui.summary("Could not load saved folders");
    assert!(
        ui.text
            .iter()
            .any(|s| s.contains("Restore the original config.json"))
    );
    assert!(!ui.text.iter().any(|s| s == "No saved folders"));
    for set in [&first, &second] {
        let path = set.local_root.to_string_lossy();
        assert!(!ui.text.iter().any(|s| {
            s.contains(set.id.as_str())
                || s.contains(path.as_ref())
                || s.contains(set.name.as_str())
        }));
        assert!(
            !ui.buttons
                .iter()
                .any(|(label, _, _)| label.contains(&set.name))
        );
    }
    assert_eq!(
        fs::symlink_metadata(&config).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(digest(&held), config_digest);
    unchanged();

    fs::rename(&held, &config).unwrap();
    app.resize(wide, &mut ui).unwrap();
    ui.summary("Could not load saved folders");
    app.action(ui.button("Refresh").0, &mut ui).unwrap();
    ui.summary("2 saved folders");
    ui.selected(&first);
    app.action(select_second, &mut ui).unwrap();
    ui.selected(&first);
    app.action(ui.button(second_label).0, &mut ui).unwrap();
    ui.selected(&second);
    assert_eq!(digest(&config), config_digest);
    unchanged();
    drop(app);
    fixture.close().unwrap();
}

#[cfg(not(target_os = "android"))]
#[test]
fn loader_preserves_saved_metadata_and_counts_each_retained_copy_record() {
    let store = tempfile::tempdir().unwrap();
    let config = r#"{
        "device_id": "0123456789abcdef0123456789abcdef",
        "sets": {"version": 2, "items": [{
            "id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "account_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "name": "Archive photos",
            "local_root": "Archive/照片",
            "mode": "receive_only",
            "enabled": false,
            "last_sync_ms": 1700000000123,
            "preserved_copies": [".centeralsync-preserved-existing/a.jpg",
                                 ".centeralsync-preserved-existing/a.jpg"]
        }]}
    }"#;
    fs::write(store.path().join("config.json"), config).unwrap();

    let rows = load_saved_folders(store.path().to_owned()).unwrap();
    assert_eq!(
        rows,
        [SavedFolder {
            id: "b".repeat(32),
            account_id: Some("a".repeat(64)),
            name: "Archive photos".into(),
            local_root: "Archive/照片".into(),
            mode: SyncMode::ReceiveOnly,
            enabled: false,
            last_sync_ms: Some(1_700_000_000_123),
            preserved_copy_count: 2,
        }]
    );
}
