//! Authored tests only; no filesystem fixture has been executed by the author.
use super::*;

#[cfg(any(unix, windows))]
fn fixture() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    // Resolve only our temporary fixture base (e.g. macOS /var -> /private/var).
    // Product root selection itself never follows symlinks or canonicalizes.
    let root = directory.path().canonicalize().unwrap();
    (directory, root)
}

#[cfg(any(unix, windows))]
#[test]
fn internal_clone_is_pinned_and_replacement_refuses_another_clone() {
    let (_temporary, root) = fixture();
    let selected = root.join("selected");
    let retained = root.join("retained-original");
    std::fs::create_dir(&selected).unwrap();
    std::fs::write(selected.join("keep"), b"retained bytes").unwrap();
    let proof = RootProof::open_existing(&selected).unwrap();
    let clone = proof.try_clone_directory().unwrap();
    assert_eq!(identity(&clone).unwrap(), proof.snapshot().identity());
    std::fs::rename(&selected, &retained).unwrap();
    std::fs::create_dir(&selected).unwrap();
    std::fs::write(selected.join("keep"), b"replacement bytes").unwrap();
    assert_eq!(clone.read("keep").unwrap(), b"retained bytes");
    assert!(proof.try_clone_directory().is_err());
    assert!(proof.verify_current().is_err());
    assert_eq!(
        std::fs::read(selected.join("keep")).unwrap(),
        b"replacement bytes"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn equal_and_ancestor_roots_overlap_but_siblings_do_not() {
    let (_temporary, root) = fixture();
    let child = root.join("child");
    let nested = child.join("nested");
    let sibling = root.join("sibling");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir(&sibling).unwrap();
    let parent = RootProof::open_existing(&root).unwrap();
    let child = RootProof::open_existing(&child).unwrap();
    let same = RootProof::open_existing(child.selected_path()).unwrap();
    let nested = RootProof::open_existing(&nested).unwrap();
    let sibling = RootProof::open_existing(&sibling).unwrap();
    assert!(parent.overlaps(&child).unwrap());
    assert!(child.overlaps(&parent).unwrap());
    assert!(child.overlaps(&nested).unwrap());
    assert!(nested.overlaps(&child).unwrap());
    assert!(child.overlaps(&same).unwrap());
    assert!(!child.overlaps(&sibling).unwrap());
    assert!(!sibling.overlaps(&nested).unwrap());
    let bytes = serde_json::to_vec(child.snapshot()).unwrap();
    let saved: RootSnapshot = serde_json::from_slice(&bytes).unwrap();
    let reopened = RootProof::open_existing(saved.selected_path()).unwrap();
    reopened.verify_snapshot(&saved).unwrap();
    assert_eq!(reopened.snapshot().identity(), child.snapshot().identity());
}

#[cfg(any(unix, windows))]
#[test]
fn held_root_replacement_is_an_error_and_never_adopts_new_contents() {
    let (_temporary, root) = fixture();
    let selected = root.join("selected");
    let retained = root.join("retained-original");
    std::fs::create_dir(&selected).unwrap();
    std::fs::write(selected.join("keep"), b"original owned bytes").unwrap();
    let proof = RootProof::open_existing(&selected).unwrap();
    let saved = proof.snapshot().clone();
    std::fs::rename(&selected, &retained).unwrap();
    std::fs::create_dir(&selected).unwrap();
    std::fs::write(selected.join("keep"), b"different replacement bytes").unwrap();
    assert!(proof.verify_current().is_err());
    let replacement = RootProof::open_existing(&selected).unwrap();
    assert!(replacement.verify_snapshot(&saved).is_err());
    assert!(proof.overlaps(&replacement).is_err());
    assert_eq!(
        std::fs::read(retained.join("keep")).unwrap(),
        b"original owned bytes"
    );
    assert_eq!(
        std::fs::read(selected.join("keep")).unwrap(),
        b"different replacement bytes"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn changed_ancestor_is_rejected_even_when_selected_directory_identity_survives() {
    let (_temporary, root) = fixture();
    let parent = root.join("parent");
    let selected = parent.join("selected");
    let parked = root.join("parked-selected");
    let old_parent = root.join("old-parent");
    std::fs::create_dir_all(&selected).unwrap();
    let proof = RootProof::open_existing(&selected).unwrap();
    let saved_identity = proof.snapshot().identity();
    std::fs::rename(&selected, &parked).unwrap();
    std::fs::rename(&parent, &old_parent).unwrap();
    std::fs::create_dir(&parent).unwrap();
    std::fs::rename(&parked, &selected).unwrap();
    let now = RootProof::open_existing(&selected).unwrap();
    assert_eq!(now.snapshot().identity(), saved_identity);
    assert_ne!(now.snapshot().ancestry(), proof.snapshot().ancestry());
    assert!(proof.verify_current().is_err());
    assert!(now.verify_snapshot(proof.snapshot()).is_err());
}

#[cfg(unix)]
#[test]
fn explicit_symlinks_parent_traversal_and_missing_roots_are_not_adopted() {
    use std::os::unix::fs::symlink;
    let (_temporary, root) = fixture();
    let target = root.join("target");
    let nested = target.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    let link = root.join("link");
    symlink(&target, &link).unwrap();
    assert!(RootProof::open_existing(&link).is_err());
    assert!(RootProof::open_existing(link.join("nested")).is_err());
    assert!(RootProof::open_existing(target.join("../target/nested")).is_err());
    assert!(RootProof::open_existing("").is_err());
    let missing = root.join("missing");
    assert!(RootProof::open_existing(&missing).is_err());
    assert!(!missing.exists());
    let proof = RootProof::open_existing(&nested).unwrap();
    std::fs::rename(&nested, target.join("old-nested")).unwrap();
    symlink(target.join("old-nested"), &nested).unwrap();
    assert!(proof.verify_current().is_err());
}

#[cfg(any(unix, windows))]
#[test]
fn serialized_descriptions_do_not_bypass_a_live_proof() {
    let (_temporary, root) = fixture();
    let proof = RootProof::open_existing(&root).unwrap();
    let saved = serde_json::to_value(proof.snapshot()).unwrap();
    for field in ["version", "identity_scheme", "ancestry", "selected_path"] {
        let mut changed = saved.clone();
        match field {
            "version" => changed[field] = serde_json::json!(2),
            "identity_scheme" => changed[field] = serde_json::json!("foreign-device-inode-v1"),
            "ancestry" => changed[field] = serde_json::json!([]),
            "selected_path" => changed[field] = serde_json::json!("relative"),
            _ => unreachable!(),
        }
        let untrusted: RootSnapshot = serde_json::from_value(changed).unwrap();
        assert!(
            proof.verify_snapshot(&untrusted).is_err(),
            "description bypassed proof via {field}"
        );
    }
    let mut unknown = saved;
    unknown["trusted"] = serde_json::json!(true);
    assert!(serde_json::from_value::<RootSnapshot>(unknown).is_err());
}

#[cfg(not(any(unix, windows)))]
#[test]
fn unsupported_platform_does_not_invent_root_identity() {
    assert!(
        matches!(RootProof::open_existing("."), Err(Error::Centeral(message))
        if message.contains("unavailable on this platform"))
    );
}
