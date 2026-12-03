//! Recoverable, no-replace directory spelling changes within pinned parents.
use super::{Error, Manifest, Result, is_hex, portable_identity, storage, validate_path};
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included};
use unicode_normalization::UnicodeNormalization;

const MAX_JOURNAL_BYTES: usize = 32 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    device: u64,
    inode: u64,
}

fn identity(dir: &Dir) -> Result<Identity> {
    let metadata = dir.dir_metadata()?;
    Ok(Identity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Journal {
    version: u32,
    #[serde(default)]
    deletions_recorded: bool,
    pub(crate) old: String,
    pub(crate) new: String,
    pub(crate) temporary: String,
    root: Identity,
    parent: Identity,
    directory: Identity,
}

fn components(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn joined(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.into()
    } else {
        format!("{parent}/{name}")
    }
}

fn exact_directory(parent: &Dir, name: &str) -> Result<Option<Identity>> {
    directory_allowing_retired_file(parent, name, || false)
}

fn directory_allowing_retired_file(
    parent: &Dir,
    name: &str,
    mut retired: impl FnMut() -> bool,
) -> Result<Option<Identity>> {
    let mut found = None;
    let mut found_file = false;
    for entry in parent.entries()? {
        let entry = entry?;
        let raw_name = entry.file_name();
        let Some(candidate) = raw_name.to_str() else {
            continue;
        };
        // Normalization may change on disk; a requested case change must not.
        if !candidate.nfc().eq(name.nfc()) {
            continue;
        }
        if found.is_some() || found_file {
            return Err(Error::UnsafePath(format!(
                "ambiguous directory normalization: {name}"
            )));
        }
        let kind = entry.file_type()?;
        if kind.is_file() && !kind.is_symlink() && retired() {
            found_file = true;
            continue;
        }
        if !kind.is_dir() || kind.is_symlink() {
            return Err(Error::UnsafePath(format!(
                "directory name changed type: {name}"
            )));
        }
        // Drop this child handle before any Windows move. Parent handles stay
        // open: cap-std intentionally denies their FILE_SHARE_DELETE access.
        found = Some(identity(&parent.open_dir_nofollow(&raw_name)?)?);
    }
    let Some(found) = found else {
        return Ok(None);
    };
    // Linux and NTFS may store NFC/NFD as distinct names. A normalized match is
    // complete only when the requested path resolves to that same directory.
    let requested = match parent.open_dir_nofollow(name) {
        Ok(directory) => identity(&directory)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if requested != found {
        return Err(Error::Centeral(
            "directory identity changed while resolving its spelling".into(),
        ));
    }
    Ok(Some(found))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn move_no_replace(parent: &Dir, old: &str, new: &str) -> Result<()> {
    rustix::fs::renameat_with(parent, old, parent, new, rustix::fs::RenameFlags::NOREPLACE)
        .map_err(std::io::Error::from)?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn move_no_replace(parent: &Dir, old: &str, new: &str) -> Result<()> {
    // The kept-open cap-std parent denies directory deletion/rename; winx returns
    // its verbatim path. Names below are validated single components, never paths.
    let file = parent.try_clone()?.into_std_file();
    let base = winx::file::get_file_path(&file)?;
    atomicwrites::move_atomic(&base.join(old), &base.join(new))?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn move_no_replace(_parent: &Dir, _old: &str, _new: &str) -> Result<()> {
    Err(Error::Centeral(
        "safe directory case changes are unavailable on this platform".into(),
    ))
}

impl Journal {
    fn validate(&self) -> Result<()> {
        validate_path(&self.old)?;
        validate_path(&self.new)?;
        let (parent, old) = components(&self.old);
        let (new_parent, new) = components(&self.new);
        let (temporary_parent, temporary) = components(&self.temporary);
        let token = temporary.strip_prefix(".centeralsync-recase-");
        if self.version != 1
            || parent != new_parent
            || parent != temporary_parent
            || old == new
            || portable_identity(old) != portable_identity(new)
            || token.is_none_or(|token| !is_hex(token, 32))
        {
            return Err(Error::Centeral(
                "invalid directory case-change recovery record".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn begin(
        root: &Dir,
        state: &Dir,
        journal_name: &str,
        old: String,
        new: String,
    ) -> Result<Self> {
        if storage::read_optional_bounded(state, journal_name, MAX_JOURNAL_BYTES)?.is_some() {
            return Err(Error::Centeral(
                "a directory case change still needs recovery".into(),
            ));
        }
        validate_path(&old)?;
        validate_path(&new)?;
        let (parent, old_name) = storage::parent(root, &old, false)?;
        let old_identity = exact_directory(&parent, &old_name)?.ok_or_else(|| {
            Error::Centeral("directory disappeared before its case change".into())
        })?;
        let journal = Self {
            version: 1,
            deletions_recorded: true,
            temporary: joined(
                components(&old).0,
                &format!(
                    ".centeralsync-recase-{}",
                    hex::encode(rand::random::<[u8; 16]>())
                ),
            ),
            root: identity(root)?,
            parent: identity(&parent)?,
            directory: old_identity,
            old,
            new,
        };
        journal.validate()?;
        for name in [components(&journal.new).1, components(&journal.temporary).1] {
            if exact_directory(&parent, name)?.is_some() {
                return Err(Error::Centeral(
                    "directory case-change destination already exists".into(),
                ));
            }
        }
        // The complete old/temp/new identity mapping is durable before either move.
        storage::atomic_write(state, journal_name, &serde_json::to_vec(&journal)?)?;
        Ok(journal)
    }

    pub(crate) fn load(state: &Dir, name: &str) -> Result<Option<Self>> {
        let Some((bytes, _)) = storage::read_optional_bounded(state, name, MAX_JOURNAL_BYTES)?
        else {
            return Ok(None);
        };
        let journal: Self = serde_json::from_slice(&bytes)?;
        journal.validate()?;
        Ok(Some(journal))
    }

    pub(crate) fn complete(&self, root: &Dir) -> Result<()> {
        let Err(error) = self.complete_inner(root) else {
            return Ok(());
        };
        if let Ok((parent, _)) = storage::parent(root, &self.old, false)
            && identity(root).ok().as_ref() == Some(&self.root)
            && identity(&parent).ok().as_ref() == Some(&self.parent)
        {
            for location in [&self.temporary, &self.new] {
                if exact_directory(&parent, components(location).1)
                    .ok()
                    .flatten()
                    .as_ref()
                    == Some(&self.directory)
                {
                    return Err(Error::Preserved {
                        message: error.to_string(),
                        location: location.clone(),
                    });
                }
            }
        }
        Err(error)
    }

    fn complete_inner(&self, root: &Dir) -> Result<()> {
        self.validate()?;
        if !self.deletions_recorded {
            return Err(Error::Centeral(
                "older interrupted directory case change needs review; files and recovery record retained".into(),
            ));
        }
        let (parent, old) = storage::parent(root, &self.old, false)?;
        if identity(root)? != self.root || identity(&parent)? != self.parent {
            return Err(Error::Centeral(
                "directory recovery root or parent identity changed".into(),
            ));
        }
        let new = components(&self.new).1;
        let temporary = components(&self.temporary).1;
        // Only a completed publication releases the old and temporary spellings.
        // Look for that proof only if an ordinary file actually reused a name.
        let mut retired_file = false;
        let mut published = || {
            let at_final =
                matches!(exact_directory(&parent, new), Ok(Some(id)) if id == self.directory);
            retired_file |= at_final;
            at_final
        };
        let observed = [
            directory_allowing_retired_file(&parent, &old, &mut published)?,
            directory_allowing_retired_file(&parent, temporary, published)?,
            exact_directory(&parent, new)?,
        ];
        if retired_file && observed[2].as_ref() != Some(&self.directory) {
            return Err(Error::Centeral(
                "directory identity changed during recovery".into(),
            ));
        }
        let owned = self.owned_location(&observed)?;
        if owned == 2 {
            #[cfg(unix)]
            storage::sync_directory(&parent)?;
            return Ok(());
        }
        if owned == 0 {
            if observed[1].is_some() || observed[2].is_some() {
                return Err(Error::Centeral(
                    "directory destination appeared; original remains in place".into(),
                ));
            }
            move_no_replace(&parent, &old, temporary)?;
            #[cfg(unix)]
            storage::sync_directory(&parent)?;
        }
        if exact_directory(&parent, temporary)?.as_ref() != Some(&self.directory) {
            return Err(Error::Preserved {
                message: "directory identity changed during its first move".into(),
                location: self.temporary.clone(),
            });
        }
        if let Err(error) = move_no_replace(&parent, temporary, new) {
            // Try only an exclusive rollback. A concurrent old/new occupant is
            // never removed or replaced; the journal keeps the retained location.
            let rollback = move_no_replace(&parent, temporary, &old);
            #[cfg(unix)]
            if rollback.is_ok() {
                storage::sync_directory(&parent)?;
            }
            let location = if rollback.is_ok() {
                self.old.clone()
            } else {
                self.temporary.clone()
            };
            return Err(Error::Preserved {
                message: format!(
                    "cannot publish directory spelling: {error}; rollback: {:?}",
                    rollback.err()
                ),
                location,
            });
        }
        if exact_directory(&parent, new)?.as_ref() != Some(&self.directory) {
            return Err(Error::Preserved {
                message: "directory identity changed during publication".into(),
                location: self.new.clone(),
            });
        }
        #[cfg(unix)]
        storage::sync_directory(&parent)?;
        Ok(())
    }

    fn owned_location(&self, observed: &[Option<Identity>; 3]) -> Result<usize> {
        let owned = observed
            .iter()
            .enumerate()
            .filter_map(|(index, value)| (value.as_ref() == Some(&self.directory)).then_some(index))
            .collect::<Vec<_>>();
        // A normalization-only journal from an older version can name the same
        // unique directory twice on HFS+. Both lookups already prove its identity.
        // Do not apply this exception to case changes or an owned temporary path.
        if owned.as_slice() == [0, 2]
            && components(&self.old)
                .1
                .nfc()
                .eq(components(&self.new).1.nfc())
        {
            return Ok(2);
        }
        if owned.len() != 1 {
            return Err(Error::Centeral(
                "directory recovery identity is missing or ambiguous; no names were changed".into(),
            ));
        }
        Ok(owned[0])
    }

    pub(crate) fn rewrite_preserved(&self, paths: &mut Vec<String>) {
        paths.retain(|path| path != &self.temporary && path != &self.old && path != &self.new);
        for path in paths {
            *path = rewrite_prefix(
                &rewrite_prefix(path, &self.temporary, &self.new),
                &self.old,
                &self.new,
            );
        }
    }
}

pub(crate) fn clear(state: &Dir, name: &str) -> Result<()> {
    state.remove_file(name)?;
    #[cfg(unix)]
    storage::sync_directory(state)?;
    Ok(())
}

fn rewrite_prefix(path: &str, old: &str, new: &str) -> String {
    if path == old {
        return new.into();
    }
    path.strip_prefix(old)
        .and_then(|suffix| suffix.strip_prefix('/'))
        .map_or_else(|| path.into(), |suffix| format!("{new}/{suffix}"))
}

/// Move only the completed directory's keys, retaining their owned path buffers.
/// On collision the caller discards this run's local manifest, including any
/// entries already moved.
pub(super) fn rebase_local(local: &mut Manifest, old: &str, new: &str) -> Result<()> {
    // '/' and '0' are consecutive bytes. These bounds cover every descendant
    // and exclude siblings even when their names start with the old spelling.
    let start = format!("{old}/");
    let end = format!("{old}0");
    let descendants = (Included(&start), Excluded(&end));
    let exact = local.entries.remove_entry(old);
    // Reserve only affected entries, then extract the range without restarting
    // its tree search for each key. The exact count avoids copying a growing
    // staging buffer for large directories.
    let count =
        usize::from(exact.is_some()) + local.entries.range::<String, _>(descendants).count();
    let mut moved = Vec::with_capacity(count);
    moved.extend(exact);
    moved.extend(local.entries.extract_if(descendants, |_, _| true));
    let bulk = moved.len() >= local.entries.len();
    let rewritten = moved.into_iter().map(|(mut path, entry)| {
        path.replace_range(..old.len(), new);
        (path, entry)
    });
    if bulk {
        // When most entries moved, a sorted rebuild avoids one insertion per
        // key. It visits no more unaffected entries than affected entries.
        let mut rebased = rewritten.collect::<BTreeMap<_, _>>();
        if local.entries.keys().any(|path| rebased.contains_key(path)) {
            return Err(Error::Centeral(
                "local paths collided after directory case change".into(),
            ));
        }
        // Keep the larger rebuilt tree and insert the smaller remainder.
        rebased.append(&mut local.entries);
        local.entries = rebased;
    } else {
        // Small directory changes leave the rest of the tree in place.
        for (path, entry) in rewritten {
            if local.entries.insert(path, entry).is_some() {
                return Err(Error::Centeral(
                    "local paths collided after directory case change".into(),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn parent_spellings(manifest: &Manifest) -> Result<BTreeMap<String, &str>> {
    use std::collections::btree_map::Entry;

    let mut parents = BTreeMap::new();
    for (path, entry) in &manifest.entries {
        if entry.deleted {
            continue;
        }
        let Some((mut parent, _)) = path.rsplit_once('/') else {
            continue;
        };
        // '/' is a stable NFC boundary, and portable_identity removes the
        // contextual capital-sigma case before lowercasing. Its ancestor keys
        // are therefore slash-delimited prefixes of this one normalized key.
        let mut key = portable_identity(parent);
        loop {
            match parents.entry(key) {
                Entry::Occupied(slot) => {
                    if *slot.get() != parent {
                        return Err(Error::UnsafePath(format!(
                            "case-colliding directory paths: {path}"
                        )));
                    }
                    // This exact spelling already established all ancestors.
                    break;
                }
                Entry::Vacant(slot) => {
                    let next = parent.rsplit_once('/').map(|(ancestor, _)| {
                        // Normalization/casing can change UTF-8 byte lengths;
                        // split the raw and normalized paths independently.
                        let (normalized, _) = slot
                            .key()
                            .rsplit_once('/')
                            .expect("portable identity preserves separators");
                        (ancestor, normalized.to_owned())
                    });
                    slot.insert(parent);
                    let Some((ancestor, ancestor_key)) = next else {
                        break;
                    };
                    parent = ancestor;
                    key = ancestor_key;
                }
            }
        }
    }
    Ok(parents)
}

pub(crate) fn ordered_parents(manifest: &Manifest) -> Result<Vec<&str>> {
    let mut wanted = parent_spellings(manifest)?
        .into_values()
        .collect::<Vec<_>>();
    wanted.sort_by_cached_key(|&path| (path.matches('/').count(), path));
    Ok(wanted)
}

// Only the requested spellings are fixed. Recheck the tree from the first
// parent after every move so concurrent changes and newly reachable children surface.
pub(crate) fn next(root: &Dir, wanted: &[&str]) -> Result<Option<(String, String)>> {
    for &path in wanted {
        let (parent, name) = match storage::parent(root, path, false) {
            Ok(value) => value,
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if exact_directory(&parent, &name)?.is_some() {
            continue;
        }
        let mut alias = None;
        for entry in parent.entries()? {
            let entry = entry?;
            let raw = entry.file_name();
            let Some(candidate) = raw.to_str() else {
                continue;
            };
            if portable_identity(candidate) != portable_identity(&name) {
                continue;
            }
            if !entry.file_type()?.is_dir() || entry.file_type()?.is_symlink() || alias.is_some() {
                return Err(Error::UnsafePath(format!(
                    "ambiguous directory spelling: {path}"
                )));
            }
            alias = Some(candidate.to_owned());
        }
        if let Some(alias) = alias {
            return Ok(Some((joined(components(path).0, &alias), path.to_owned())));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct Fixture {
        // Drop pinned handles before TempDir cleanup, especially on Windows.
        root_dir: Dir,
        state_dir: Dir,
        root: tempfile::TempDir,
        state: tempfile::TempDir,
    }
    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            let root_dir = storage::directory(&root.path().canonicalize().unwrap(), false).unwrap();
            let state_dir =
                storage::directory(&state.path().canonicalize().unwrap(), false).unwrap();
            std::fs::create_dir(root.path().join("Docs")).unwrap();
            std::fs::write(root.path().join("Docs/note"), b"original").unwrap();
            Self {
                root,
                state,
                root_dir,
                state_dir,
            }
        }
        fn begin(&self) -> Journal {
            Journal::begin(
                &self.root_dir,
                &self.state_dir,
                "case.json",
                "Docs".into(),
                "docs".into(),
            )
            .unwrap()
        }
        fn contents(&self, path: &str) -> Vec<u8> {
            std::fs::read(self.root.path().join(path)).unwrap()
        }
    }

    #[test]
    fn parent_spellings_shared_ancestors_match_full_walk() {
        // Frozen full walk: compare complete maps, ordering and first collision.
        // Separate slash boundaries must survive NFC composition, lowercase
        // expansion and length changes in both ancestor and child components.
        fn full_walk(manifest: &Manifest) -> Result<BTreeMap<String, &str>> {
            let mut parents = BTreeMap::new();
            for (path, entry) in &manifest.entries {
                if entry.deleted {
                    continue;
                }
                let mut current = path.as_str();
                while let Some((parent, _)) = current.rsplit_once('/') {
                    let key = portable_identity(parent);
                    if parents.insert(key, parent).is_some_and(|old| old != parent) {
                        return Err(Error::UnsafePath(format!(
                            "case-colliding directory paths: {path}"
                        )));
                    }
                    current = parent;
                }
            }
            Ok(parents)
        }
        let live = crate::ManifestEntry {
            content_hash: "0".repeat(64),
            size: 1,
            modified_ms: 1,
            deleted: false,
            origin: "a".into(),
            chunks: 1,
            object_key: None,
        };
        let deleted = crate::ManifestEntry {
            content_hash: String::new(),
            size: 0,
            deleted: true,
            chunks: 0,
            ..live.clone()
        };
        let mut shared = Manifest::default();
        for directory in [
            "Tree/A/B/C/D/E/F",
            "Tree/A/B/C/D/E/G",
            "Treehouse/A/B",
            "Nfc/Cafe\u{301}/İ",
            "Boundary/A/\u{301}leaf/İ",
            "Boundary/\u{1100}/\u{1161}/Tail",
            "Hangul/\u{1100}\u{1161}\u{11a8}/İ",
            "Greek/ΟΣ/Σ\u{301}/ς",
            "Greek/Ος/ς",
            "Length/İ/Cafe\u{301}/\u{1100}\u{1161}",
        ] {
            for index in 0..16 {
                shared
                    .entries
                    .insert(format!("{directory}/file{index:02}"), live.clone());
            }
        }
        for index in 0..8 {
            shared.entries.insert(
                format!("Disjoint{index:02}/Cafe\u{301}/İ/\u{1100}\u{1161}\u{11a8}/E/F/G/H/file"),
                live.clone(),
            );
        }
        shared.entries.insert("Tree/a/old".into(), deleted.clone());
        assert!(full_walk(&shared).is_ok());
        for (left, right) in [
            ("Docs/Sub", "docs/Other"),
            ("Docs/Sub", "Docs/sub"),
            ("Café/Sub", "Cafe\u{301}/Other"),
            ("Σ/Sub", "σ/Other"),
            ("ΟΣ/Sub", "οσ/Other"),
            ("σ/Sub", "ς/Other"),
            ("Expand/İ/Leaf", "Expand/i\u{307}/Other"),
            ("Marks/A/\u{301}leaf", "Marks/Á/leaf"),
            ("Korean/\u{1100}\u{1161}\u{11a8}/Sub", "Korean/각/Other"),
            ("Separated/\u{1100}/\u{1161}", "Separated/가/Other"),
            ("Child/Root/Cafe\u{301}", "Child/Root/CAFÉ"),
        ] {
            for tombstones in 0..4 {
                let mut manifest = shared.clone();
                for (side, directory) in [left, right].into_iter().enumerate() {
                    let entry = if tombstones & (1 << side) == 0 {
                        &live
                    } else {
                        &deleted
                    };
                    for name in ["first", "second", "nested/third"] {
                        manifest
                            .entries
                            .insert(format!("{directory}/{name}"), entry.clone());
                    }
                }
                let collision = |error| match error {
                    Error::UnsafePath(message) => message,
                    other => panic!("unexpected parent-planning error: {other}"),
                };
                let expected = full_walk(&manifest).map_err(collision);
                assert_eq!(parent_spellings(&manifest).map_err(collision), expected);
                let expected = expected.map(|parents| {
                    let mut wanted = parents.into_values().collect::<Vec<_>>();
                    wanted.sort_by_key(|path| (path.matches('/').count(), *path));
                    wanted
                });
                assert_eq!(ordered_parents(&manifest).map_err(collision), expected);
            }
        }
    }

    #[test]
    fn ordered_parents_rechecks_earlier_siblings_when_the_tree_changes() {
        let f = Fixture::new();
        let live = crate::ManifestEntry {
            content_hash: "0".repeat(64),
            size: 1,
            modified_ms: 1,
            deleted: false,
            origin: "a".into(),
            chunks: 1,
            object_key: None,
        };
        let deleted = crate::ManifestEntry {
            deleted: true,
            content_hash: String::new(),
            size: 0,
            chunks: 0,
            ..live.clone()
        };
        let manifest = Manifest {
            entries: BTreeMap::from([
                ("Zoo/nested/note".into(), live.clone()),
                ("Zoo/nested/other".into(), live.clone()),
                ("docs/note".into(), live),
                ("gone/note".into(), deleted),
            ]),
        };
        let wanted = ordered_parents(&manifest).unwrap();
        assert_eq!(wanted, ["Zoo", "docs", "Zoo/nested"]);
        assert_eq!(
            next(&f.root_dir, &wanted).unwrap(),
            Some(("Docs".into(), "docs".into()))
        );
        std::fs::create_dir_all(f.root.path().join("zoo/Nested")).unwrap();
        for expected in [
            ("zoo", "Zoo"),
            ("Docs", "docs"),
            ("Zoo/Nested", "Zoo/nested"),
        ] {
            let (old, new) = next(&f.root_dir, &wanted).unwrap().unwrap();
            assert_eq!((old.as_str(), new.as_str()), expected);
            let journal = Journal::begin(&f.root_dir, &f.state_dir, "case.json", old, new).unwrap();
            journal.complete(&f.root_dir).unwrap();
            clear(&f.state_dir, "case.json").unwrap();
        }
        assert_eq!(next(&f.root_dir, &wanted).unwrap(), None);
    }

    #[test]
    fn oversized_recase_record_blocks_recovery_and_new_moves() {
        let f = Fixture::new();
        let bytes = vec![b' '; MAX_JOURNAL_BYTES + 1];
        storage::atomic_write(&f.state_dir, "case.json", &bytes).unwrap();
        let error = Journal::load(&f.state_dir, "case.json").unwrap_err();
        assert!(error.to_string().contains("bounded read limit"));
        let error = Journal::begin(
            &f.root_dir,
            &f.state_dir,
            "case.json",
            "Docs".into(),
            "docs".into(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("bounded read limit"));
        assert_eq!(
            std::fs::read(f.state.path().join("case.json")).unwrap(),
            bytes
        );
        assert_eq!(f.contents("Docs/note"), b"original");
    }

    #[test]
    fn legacy_interrupted_recase_retains_its_record_and_actual_files() {
        let f = Fixture::new();
        let journal = f.begin();
        move_no_replace(&f.root_dir, "Docs", components(&journal.temporary).1).unwrap();
        move_no_replace(&f.root_dir, components(&journal.temporary).1, "docs").unwrap();
        // Exactly the former schema: no proof that old-path deletions preceded
        // this already-completed directory move.
        let mut legacy = serde_json::to_value(&journal).unwrap();
        legacy.as_object_mut().unwrap().remove("deletions_recorded");
        storage::atomic_write(
            &f.state_dir,
            "case.json",
            &serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let before = storage::read_optional(&f.state_dir, "case.json")
            .unwrap()
            .unwrap();
        let recovered = Journal::load(&f.state_dir, "case.json").unwrap().unwrap();
        assert!(
            recovered
                .complete(&f.root_dir)
                .unwrap_err()
                .to_string()
                .contains("older interrupted directory case change needs review")
        );
        assert_eq!(
            storage::read_optional(&f.state_dir, "case.json")
                .unwrap()
                .unwrap(),
            before
        );
        assert_eq!(f.contents("docs/note"), b"original");
        assert!(exact_directory(&f.root_dir, "Docs").unwrap().is_none());
    }

    #[test]
    fn exclusive_directory_move_never_replaces_an_existing_empty_directory() {
        let f = Fixture::new();
        std::fs::create_dir(f.root.path().join("Occupied")).unwrap();
        let source = exact_directory(&f.root_dir, "Docs").unwrap();
        let destination = exact_directory(&f.root_dir, "Occupied").unwrap();
        assert!(move_no_replace(&f.root_dir, "Docs", "Occupied").is_err());
        assert_eq!(exact_directory(&f.root_dir, "Docs").unwrap(), source);
        assert_eq!(
            exact_directory(&f.root_dir, "Occupied").unwrap(),
            destination
        );
        assert_eq!(f.contents("Docs/note"), b"original");
    }

    #[test]
    fn recovery_completes_every_recorded_transition_and_keeps_late_open_file_bytes() {
        for stop_after in 0..=2 {
            let f = Fixture::new();
            std::fs::create_dir(f.root.path().join("Docs/.centeralsync-preserved-existing"))
                .unwrap();
            std::fs::write(
                f.root
                    .path()
                    .join("Docs/.centeralsync-preserved-existing/prior"),
                b"older",
            )
            .unwrap();
            let mut open = std::fs::OpenOptions::new()
                .append(true)
                .open(f.root.path().join("Docs/note"))
                .unwrap();
            let j = f.begin();
            // The actual on-disk mapping precedes the first filesystem change.
            assert!(f.state.path().join("case.json").is_file());
            if stop_after >= 1 {
                move_no_replace(&f.root_dir, "Docs", components(&j.temporary).1).unwrap();
            }
            if stop_after >= 2 {
                move_no_replace(&f.root_dir, components(&j.temporary).1, "docs").unwrap();
            }
            open.write_all(b" + late edit").unwrap();
            open.sync_all().unwrap();
            drop(open);
            drop(j);
            let recovered = Journal::load(&f.state_dir, "case.json").unwrap().unwrap();
            recovered.complete(&f.root_dir).unwrap();
            recovered.complete(&f.root_dir).unwrap();
            assert_eq!(f.contents("docs/note"), b"original + late edit");
            assert_eq!(
                f.contents("docs/.centeralsync-preserved-existing/prior"),
                b"older"
            );
            assert!(exact_directory(&f.root_dir, "Docs").unwrap().is_none());
            let mut backups = vec![
                "Docs/.centeralsync-preserved-existing/prior".into(),
                recovered.temporary.clone(),
                "Docs".into(),
                "docs".into(),
            ];
            recovered.rewrite_preserved(&mut backups);
            assert_eq!(backups, ["docs/.centeralsync-preserved-existing/prior"]);
            clear(&f.state_dir, "case.json").unwrap();
            assert!(Journal::load(&f.state_dir, "case.json").unwrap().is_none());
        }

        // These are ordinary owned directories, not an HFS+ runtime claim.
        // On Linux NFC/NFD remain distinct and require a real rename. On a
        // normalizing filesystem the same requested path may already resolve.
        for (old, new) in [
            ("cafe\u{301}", "café"),
            ("cafe\u{301}", "Café"),
            ("cafe\u{301}", "CAFÉ"),
            ("Café", "cafe\u{301}"),
            ("ΟΣ", "οσ"),
            ("οσ", "ΟΣ"),
        ] {
            let f = Fixture::new();
            std::fs::create_dir(f.root.path().join(old)).unwrap();
            std::fs::write(f.root.path().join(old).join("note"), b"unicode original").unwrap();
            let directory = identity(&f.root_dir.open_dir_nofollow(old).unwrap()).unwrap();
            let manifest = Manifest {
                entries: BTreeMap::from([(
                    format!("{new}/note"),
                    super::super::ManifestEntry {
                        content_hash: "0".repeat(64),
                        size: 16,
                        modified_ms: 1,
                        deleted: false,
                        origin: "a".into(),
                        chunks: 1,
                        object_key: None,
                    },
                )]),
            };
            let wanted = ordered_parents(&manifest).unwrap();
            let planned = next(&f.root_dir, &wanted).unwrap();
            if !old.nfc().eq(new.nfc()) {
                assert!(planned.is_some(), "a true case change still needs a move");
            } else if f.root_dir.open_dir_nofollow(new).is_err() {
                assert!(planned.is_some(), "distinct normalization needs a move");
            } else {
                assert!(
                    planned.is_none(),
                    "a resolving normalization is a fixed point"
                );
            }
            // Model an already-recorded normalization/case journal as well, so
            // restarting an old version's interrupted operation is covered.
            let j = Journal {
                version: 1,
                deletions_recorded: true,
                old: old.into(),
                new: new.into(),
                temporary: format!(".centeralsync-recase-{}", "a".repeat(32)),
                root: identity(&f.root_dir).unwrap(),
                parent: identity(&f.root_dir).unwrap(),
                directory: directory.clone(),
            };
            storage::atomic_write(&f.state_dir, "case.json", &serde_json::to_vec(&j).unwrap())
                .unwrap();
            let recovered = Journal::load(&f.state_dir, "case.json").unwrap().unwrap();
            recovered.complete(&f.root_dir).unwrap();
            recovered.complete(&f.root_dir).unwrap();
            assert_eq!(f.contents(&format!("{new}/note")), b"unicode original");
            assert_eq!(exact_directory(&f.root_dir, new).unwrap(), Some(directory));
            assert!(next(&f.root_dir, &wanted).unwrap().is_none());
            assert_eq!(f.contents("Docs/note"), b"original");
        }
    }

    #[test]
    fn completed_recase_preserves_a_file_with_the_retired_normalized_spelling() {
        let f = Fixture::new();
        f.root_dir.create_dir("Café").unwrap();
        f.root_dir
            .write("Café/note", b"journaled directory")
            .unwrap();
        let journal = Journal::begin(
            &f.root_dir,
            &f.state_dir,
            "case.json",
            "Café".into(),
            "café".into(),
        )
        .unwrap();
        journal.complete(&f.root_dir).unwrap();
        let retired = "Cafe\u{301}";
        if !f.root.path().join(retired).try_exists().unwrap() {
            f.root_dir.write(retired, b"later file").unwrap();
            journal.complete(&f.root_dir).unwrap();
            assert_eq!(f.contents(retired), b"later file");
            if !f.root.path().join("Café").try_exists().unwrap() {
                f.root_dir.write("Café", b"second file").unwrap();
                assert!(matches!(
                    exact_directory(&f.root_dir, "Café"),
                    Err(Error::UnsafePath(message)) if message == "directory name changed type: Café"
                ));
                assert!(
                    journal
                        .complete(&f.root_dir)
                        .unwrap_err()
                        .to_string()
                        .contains("ambiguous directory normalization")
                );
                assert_eq!(f.contents("Café"), b"second file");
                assert_eq!(f.contents(retired), b"later file");
                assert!(Journal::load(&f.state_dir, "case.json").unwrap().is_some());
            }
        }
        assert_eq!(f.contents("café/note"), b"journaled directory");
    }

    #[test]
    fn reused_names_block_unfinished_moves_and_allow_retry() {
        for first_move_done in [false, true] {
            let f = Fixture::new();
            let journal = f.begin();
            let temporary = components(&journal.temporary).1;
            let (current, reused) = if first_move_done {
                move_no_replace(&f.root_dir, "Docs", temporary).unwrap();
                (temporary, "Docs")
            } else {
                ("Docs", temporary)
            };
            f.root_dir.write(reused, b"later file").unwrap();
            let before = f.state_dir.read("case.json").unwrap();
            let recovered = Journal::load(&f.state_dir, "case.json").unwrap().unwrap();
            let error = recovered.complete(&f.root_dir).unwrap_err();
            if first_move_done {
                assert!(
                    matches!(error, Error::Preserved { location, .. } if location == temporary)
                );
            }
            assert_eq!(f.contents(reused), b"later file");
            assert_eq!(f.contents(&format!("{current}/note")), b"original");
            assert_eq!(f.state_dir.read("case.json").unwrap(), before);
            f.root_dir.remove_file(reused).unwrap();
            recovered.complete(&f.root_dir).unwrap();
            assert_eq!(f.contents("docs/note"), b"original");
        }
    }

    #[test]
    fn retained_directory_and_late_destination_both_survive_recovery_conflict() {
        for file_destination in [false, true] {
            let f = Fixture::new();
            let j = f.begin();
            move_no_replace(&f.root_dir, "Docs", components(&j.temporary).1).unwrap();
            if file_destination {
                std::fs::write(f.root.path().join("docs"), b"late file").unwrap();
            } else {
                std::fs::create_dir(f.root.path().join("docs")).unwrap();
                std::fs::write(f.root.path().join("docs/late"), b"late directory").unwrap();
            }
            let error = j.complete(&f.root_dir).unwrap_err();
            let Error::Preserved { location, .. } = error else {
                panic!("retained location must be reported: {error}")
            };
            assert_eq!(f.contents(&format!("{location}/note")), b"original");
            assert_eq!(
                f.contents(if file_destination {
                    "docs"
                } else {
                    "docs/late"
                }),
                if file_destination {
                    b"late file".as_slice()
                } else {
                    b"late directory".as_slice()
                }
            );
            assert!(Journal::load(&f.state_dir, "case.json").unwrap().is_some());
            // Remove only the test-owned late object; retry must complete the
            // original transaction without touching the retained bytes.
            if file_destination {
                std::fs::remove_file(f.root.path().join("docs")).unwrap();
            } else {
                std::fs::remove_dir_all(f.root.path().join("docs")).unwrap();
            }
            j.complete(&f.root_dir).unwrap();
            assert_eq!(f.contents("docs/note"), b"original");
        }
    }

    #[test]
    fn recovery_refuses_substituted_directory_or_changed_root_identity() {
        let f = Fixture::new();
        let j = f.begin();
        std::fs::rename(
            f.root.path().join("Docs"),
            f.root.path().join("SavedOriginal"),
        )
        .unwrap();
        std::fs::create_dir(f.root.path().join("Docs")).unwrap();
        std::fs::write(f.root.path().join("Docs/note"), b"new owner").unwrap();
        assert!(j.complete(&f.root_dir).is_err());
        assert_eq!(f.contents("SavedOriginal/note"), b"original");
        assert_eq!(f.contents("Docs/note"), b"new owner");
        let other = Fixture::new();
        assert!(j.complete(&other.root_dir).is_err());
        assert_eq!(other.contents("Docs/note"), b"original");

        // Linux model of HFS+ observations: both canonically equivalent paths
        // resolved the single pinned directory. This is not a filesystem probe.
        let mut normalized = j.clone();
        normalized.old = "cafe\u{301}".into();
        normalized.new = "café".into();
        let owned = Some(normalized.directory.clone());
        let observed = [owned.clone(), None, owned.clone()];
        assert_eq!(normalized.owned_location(&observed).unwrap(), 2);
        assert_eq!(
            normalized
                .owned_location(&[None, owned.clone(), None])
                .unwrap(),
            1
        );
        assert!(
            normalized
                .owned_location(&[owned.clone(), owned.clone(), owned.clone()])
                .is_err()
        );
        let substituted = Some(identity(&other.root_dir).unwrap());
        assert!(
            normalized
                .owned_location(&[substituted.clone(), None, substituted])
                .is_err()
        );
        normalized.new = "CAFÉ".into();
        assert!(normalized.owned_location(&observed).is_err());

        // A sensitive filesystem can contain two distinct normalization
        // spellings. Neither raw exact spelling may win that ambiguity.
        let f = Fixture::new();
        std::fs::create_dir(f.root.path().join("cafe\u{301}")).unwrap();
        std::fs::write(f.root.path().join("cafe\u{301}/note"), b"decomposed").unwrap();
        match std::fs::create_dir(f.root.path().join("café")) {
            Ok(()) => {
                std::fs::write(f.root.path().join("café/note"), b"composed").unwrap();
                assert!(exact_directory(&f.root_dir, "café").is_err());
                assert!(exact_directory(&f.root_dir, "cafe\u{301}").is_err());
                assert_eq!(f.contents("café/note"), b"composed");
                assert_eq!(f.contents("cafe\u{301}/note"), b"decomposed");
            }
            Err(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
                assert_eq!(
                    identity(&f.root_dir.open_dir_nofollow("café").unwrap()).unwrap(),
                    identity(&f.root_dir.open_dir_nofollow("cafe\u{301}").unwrap()).unwrap()
                );
                assert!(exact_directory(&f.root_dir, "café").unwrap().is_some());
                assert_eq!(f.contents("café/note"), b"decomposed");
            }
        }
    }

    #[test]
    fn invalid_journal_components_never_start_a_move() {
        let f = Fixture::new();
        let mut j = f.begin();
        j.temporary = "../escape".into();
        assert!(j.complete(&f.root_dir).is_err());
        assert_eq!(f.contents("Docs/note"), b"original");
        assert!(exact_directory(&f.root_dir, "docs").unwrap().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_parent_guard_pins_the_path_used_by_exclusive_move() {
        let container = tempfile::tempdir().unwrap();
        let parent = container.path().join("Pinned parent");
        std::fs::create_dir(&parent).unwrap();
        let guard = storage::directory(&parent.canonicalize().unwrap(), false).unwrap();
        std::fs::create_dir(parent.join("Old")).unwrap();
        assert!(std::fs::rename(&parent, container.path().join("Moved")).is_err());
        move_no_replace(&guard, "Old", "New").unwrap();
        assert!(parent.join("New").is_dir());
        drop(guard);
        std::fs::rename(&parent, container.path().join("Moved")).unwrap();
    }
}
