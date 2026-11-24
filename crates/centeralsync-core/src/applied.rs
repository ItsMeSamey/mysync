//! Retry metadata records observed actions, never a planned whole-manifest commit.
use super::{
    Error, Manifest, ManifestEntry, Result, digest, is_hex, next_revision, storage, validate_id,
    validate_manifest, validate_path,
};
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::{Dir, Metadata};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    device: u64,
    inode: u64,
    directory: bool,
}
impl Identity {
    fn of(metadata: Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            directory: metadata.is_dir(),
        }
    }
}
fn identity_at(root: &Dir, path: &str) -> Result<Option<Identity>> {
    let (parent, name) = match storage::parent(root, path, false) {
        Ok(value) => value,
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match parent.symlink_metadata(name) {
        Ok(metadata) if metadata.is_file() || metadata.is_dir() => Ok(Some(Identity::of(metadata))),
        Ok(_) => Err(Error::UnsafePath(path.into())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Effect {
    pub(crate) before: Option<ManifestEntry>,
    pub(crate) applied: ManifestEntry,
    #[serde(default)]
    pub(crate) preserved: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    before: Option<ManifestEntry>,
    entry: ManifestEntry,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Backup {
    name: String,
    directory: Identity,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    path: String,
    physical: String,
    effect: Effect,
    original: Option<Identity>,
    publication: Option<Identity>,
    backup: Option<Backup>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    set_id: String,
    root: Identity,
    baseline_hash: String,
    applied: BTreeMap<String, Effect>,
    observations: BTreeMap<String, Observation>,
    pending: Option<Pending>,
    finishing: Option<String>,
}
pub(crate) struct Progress {
    state: Dir,
    name: String,
    journal: Journal,
    record_may_exist: bool,
    append_ready: bool,
    file_identity: Option<Identity>,
    file_length: u64,
    next_sequence: u64,
    #[cfg(test)]
    log_limit: u64,
}

fn hash(manifest: &Manifest) -> Result<String> {
    Ok(digest(&serde_json::to_vec(manifest)?))
}
fn validate_entry(path: &str, entry: &ManifestEntry) -> Result<()> {
    validate_manifest(&Manifest {
        entries: BTreeMap::from([(path.into(), entry.clone())]),
    })
}
pub(crate) fn same_content(left: &ManifestEntry, right: &ManifestEntry) -> bool {
    left.deleted == right.deleted
        && (left.deleted || (left.content_hash == right.content_hash && left.size == right.size))
}

// The wire protocol bounds individual entries at 16 KiB, but recovery snapshots
// contain whole trees. These explicit aggregate limits leave large headroom and
// fail before the next filesystem mutation, retaining the existing recovery file.
const MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;
const MAX_LOG_BYTES: usize = 512 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"CSAPLOG2";
const FRAME_HEADER: usize = 148;

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "event",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Event {
    Observe(BTreeMap<String, Observation>),
    Begin(Box<Pending>),
    Backup(Backup),
    Commit,
    DiscardPending,
    Finish(String),
    Rebase {
        old: String,
        temporary: String,
        new: String,
    },
}

fn invalid(message: &str) -> Error {
    Error::Centeral(format!(
        "invalid applied sync journal: {message}; recovery file retained"
    ))
}
fn limit_error() -> Error {
    Error::Centeral("applied sync recovery metadata exceeds the 256 MiB frame or 512 MiB log limit; existing recovery file retained; reopen before continuing, as an earlier mutation may require recovery".into())
}
fn frame(sequence: u64, payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(limit_error());
    }
    let mut bytes = Vec::with_capacity(FRAME_HEADER + payload.len());
    bytes.extend_from_slice(b"APF2");
    bytes.extend_from_slice(&sequence.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(digest(payload).as_bytes());
    let header_hash = digest(&bytes);
    bytes.extend_from_slice(header_hash.as_bytes());
    bytes.extend_from_slice(payload);
    Ok(bytes)
}
fn next_frame(bytes: &[u8], sequence: u64) -> Result<Option<(&[u8], usize)>> {
    if bytes.len() < FRAME_HEADER {
        // Only an actual EOF prefix of a frame is recoverable. Detect malformed
        // magic/sequence even when the remainder of its header was not written.
        let magic_len = bytes.len().min(4);
        if bytes[..magic_len] != b"APF2"[..magic_len] {
            return Err(invalid("frame magic"));
        }
        let sequence_len = bytes.len().saturating_sub(4).min(8);
        if bytes.len() > 4 && bytes[4..4 + sequence_len] != sequence.to_le_bytes()[..sequence_len] {
            return Err(invalid("frame sequence"));
        }
        return Ok(None);
    }
    let header = &bytes[..FRAME_HEADER];
    if &header[..4] != b"APF2"
        || header[4..12] != sequence.to_le_bytes()
        || &header[84..148] != digest(&header[..84]).as_bytes()
    {
        return Err(invalid("frame header checksum or sequence"));
    }
    if !std::str::from_utf8(&header[20..84]).is_ok_and(|value| is_hex(value, 64)) {
        return Err(invalid("frame payload digest encoding"));
    }
    let length = u64::from_le_bytes(header[12..20].try_into().expect("fixed header"));
    if length > MAX_FRAME_BYTES as u64 {
        return Err(limit_error());
    }
    let length = usize::try_from(length).map_err(|_| limit_error())?;
    let end = FRAME_HEADER.checked_add(length).ok_or_else(limit_error)?;
    if bytes.len() < end {
        return Ok(None);
    }
    let payload = &bytes[FRAME_HEADER..end];
    if &header[20..84] != digest(payload).as_bytes() {
        return Err(invalid("frame payload checksum"));
    }
    Ok(Some((payload, end)))
}
fn validate_effect(path: &str, effect: &Effect) -> Result<()> {
    validate_entry(path, &effect.applied)?;
    if let Some(before) = &effect.before {
        validate_entry(path, before)?;
    }
    Ok(())
}
fn validate_pending(pending: &Pending) -> Result<()> {
    validate_path(&pending.path)?;
    validate_path(&pending.physical)?;
    validate_effect(&pending.path, &pending.effect)?;
    if pending.effect.applied.deleted != pending.publication.is_none()
        || pending
            .publication
            .as_ref()
            .is_some_and(|identity| identity.directory)
        || pending.backup.as_ref().is_some_and(|backup| {
            !backup.directory.directory
                || backup
                    .name
                    .strip_prefix(".centeralsync-preserved-")
                    .is_none_or(|token| !is_hex(token, 32))
        })
    {
        return Err(invalid("mutation witness"));
    }
    Ok(())
}
fn validate_observations(observations: &BTreeMap<String, Observation>) -> Result<()> {
    for (path, observed) in observations {
        validate_entry(path, &observed.entry)?;
        if let Some(before) = &observed.before {
            validate_entry(path, before)?;
        }
    }
    Ok(())
}
fn validate_journal(journal: &Journal) -> Result<()> {
    validate_id(&journal.set_id)?;
    if journal.version != 2
        || !journal.root.directory
        || !is_hex(&journal.baseline_hash, 64)
        || journal
            .finishing
            .as_ref()
            .is_some_and(|value| !is_hex(value, 64))
    {
        return Err(invalid("checkpoint header"));
    }
    for (path, effect) in &journal.applied {
        validate_effect(path, effect)?;
    }
    validate_observations(&journal.observations)?;
    if let Some(pending) = &journal.pending {
        validate_pending(pending)?;
    }
    Ok(())
}
fn path_parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn validate_event(journal: &Journal, event: &Event) -> Result<()> {
    match event {
        Event::Begin(pending) => {
            if journal.pending.is_some()
                || pending.backup.is_some()
                || !pending.effect.preserved.is_empty()
            {
                return Err(invalid("begin transition"));
            }
            validate_pending(pending)?;
            if journal
                .applied
                .get(&pending.path)
                .is_some_and(|old| old.before != pending.effect.before)
            {
                return Err(invalid("begin predecessor"));
            }
        }
        Event::Backup(backup) => {
            if journal
                .pending
                .as_ref()
                .is_none_or(|pending| pending.backup.is_some())
                || !backup.directory.directory
                || backup
                    .name
                    .strip_prefix(".centeralsync-preserved-")
                    .is_none_or(|token| !is_hex(token, 32))
            {
                return Err(invalid("backup transition"));
            }
        }
        Event::Commit | Event::DiscardPending => {
            if journal.pending.is_none() {
                return Err(invalid("missing pending mutation"));
            }
        }
        Event::Observe(observations) => {
            if journal.pending.is_some() {
                return Err(invalid("observation while pending"));
            }
            validate_observations(observations)?;
        }
        Event::Finish(value) => {
            if journal.pending.is_some() || !is_hex(value, 64) {
                return Err(invalid("finish transition"));
            }
        }
        Event::Rebase {
            old,
            temporary,
            new,
        } => {
            validate_path(old)?;
            validate_path(new)?;
            let token = temporary
                .rsplit('/')
                .next()
                .unwrap_or("")
                .strip_prefix(".centeralsync-recase-");
            if journal.pending.is_some()
                || old == new
                || path_parent(old) != path_parent(new)
                || path_parent(old) != path_parent(temporary)
                || super::portable_identity(old) != super::portable_identity(new)
                || token.is_none_or(|token| !is_hex(token, 32))
            {
                return Err(invalid("recase transition"));
            }
        }
    }
    Ok(())
}
fn insert_effect(journal: &mut Journal, path: String, mut effect: Effect) {
    if let Some(previous) = journal.applied.get(&path) {
        let mut known = effect.preserved.iter().cloned().collect::<BTreeSet<_>>();
        for location in &previous.preserved {
            if known.insert(location.clone()) {
                effect.preserved.push(location.clone());
            }
        }
    }
    journal.applied.insert(path, effect);
}
fn rewrite_prefix(path: &str, old: &str, new: &str) -> String {
    if path == old {
        return new.into();
    }
    path.strip_prefix(old)
        .and_then(|suffix| suffix.strip_prefix('/'))
        .map_or_else(|| path.into(), |suffix| format!("{new}/{suffix}"))
}
fn apply_event(journal: &mut Journal, event: Event) {
    match event {
        Event::Observe(observations) => journal.observations = observations,
        Event::Begin(pending) => journal.pending = Some(*pending),
        Event::Backup(backup) => {
            journal.pending.as_mut().expect("validated pending").backup = Some(backup)
        }
        Event::Commit => {
            let mut pending = journal.pending.take().expect("validated pending");
            remember_backup(&mut pending);
            insert_effect(journal, pending.path, pending.effect);
        }
        Event::DiscardPending => journal.pending = None,
        Event::Finish(value) => journal.finishing = Some(value),
        Event::Rebase {
            old,
            temporary,
            new,
        } => {
            for effect in journal.applied.values_mut() {
                effect
                    .preserved
                    .retain(|path| path != &temporary && path != &old && path != &new);
                for path in &mut effect.preserved {
                    *path = rewrite_prefix(&rewrite_prefix(path, &temporary, &new), &old, &new);
                }
            }
        }
    }
}
fn checkpoint(journal: &Journal) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(journal)?;
    let mut bytes = MAGIC.to_vec();
    bytes.extend(frame(0, &payload)?);
    Ok(bytes)
}
fn decode_log(bytes: &[u8]) -> Result<Journal> {
    if bytes.len() > MAX_LOG_BYTES {
        return Err(limit_error());
    }
    if !bytes.starts_with(MAGIC) {
        return Err(invalid("missing framed checkpoint"));
    }
    let (payload, consumed) = next_frame(&bytes[MAGIC.len()..], 0)?
        .ok_or_else(|| invalid("incomplete atomic checkpoint"))?;
    let mut journal: Journal = serde_json::from_slice(payload)?;
    validate_journal(&journal)?;
    let mut offset = MAGIC.len() + consumed;
    let mut sequence = 1u64;
    while offset < bytes.len() {
        let Some((payload, consumed)) = next_frame(&bytes[offset..], sequence)? else {
            break;
        };
        let event: Event = serde_json::from_slice(payload)?;
        validate_event(&journal, &event)?;
        apply_event(&mut journal, event);
        offset += consumed;
        sequence = sequence
            .checked_add(1)
            .ok_or_else(|| invalid("sequence overflow"))?;
    }
    Ok(journal)
}

/// The caller owns the operation lock. Only pending mutations require the
/// synchronized root to remain accessible before its attachment can be removed.
pub(crate) fn has_pending(state: &Dir, id: &str) -> Result<bool> {
    validate_id(id)?;
    let Some((bytes, _)) =
        storage::read_optional_bounded(state, &format!("applied-{id}.json"), MAX_LOG_BYTES)?
    else {
        return Ok(false);
    };
    let journal = decode_log(&bytes)?;
    if journal.set_id != id {
        return Err(invalid("pending mutation set identity"));
    }
    Ok(journal.pending.is_some())
}

/// Validate a mode switch without opening Progress, retiring a Finish record,
/// or changing any observation, backup or pending-replacement receipt.
pub(crate) fn validate_mode_change(
    state: &Dir,
    id: &str,
    root: &Dir,
    base: &Manifest,
) -> Result<()> {
    validate_id(id)?;
    let Some((bytes, _)) =
        storage::read_optional_bounded(state, &format!("applied-{id}.json"), MAX_LOG_BYTES)?
    else {
        return Ok(());
    };
    let journal = decode_log(&bytes)?;
    let baseline_hash = hash(base)?;
    if journal.set_id != id
        || journal.root != Identity::of(root.dir_metadata()?)
        || (journal.baseline_hash != baseline_hash
            && journal.finishing.as_ref() != Some(&baseline_hash))
    {
        return Err(Error::Centeral(
            "applied sync recovery identity changed; recovery state retained".into(),
        ));
    }
    if journal.pending.is_some() {
        return Err(Error::Centeral("Finish pending folder recovery before changing sync mode. All recovery data has been kept.".into()));
    }
    Ok(())
}

/// Read committed listing metadata without opening or changing a synchronized root.
/// This display-only prefix snapshot must never authorize filesystem mutations.
pub(crate) fn preserved_for_listing(state: &Dir, id: &str) -> Result<Vec<String>> {
    use std::io::Read;
    validate_id(id)?;
    let file = match storage::read_name(state, &format!("applied-{id}.json")) {
        Ok(file) => file,
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let length = file.metadata()?.len();
    if length > MAX_LOG_BYTES as u64 {
        return Err(limit_error());
    }
    // A concurrent append can extend this file. Decode only the observed prefix,
    // retaining the same incomplete-EOF rules as normal replay. Atomic replacement
    // or unlink leaves our opened regular-file snapshot available until this read ends.
    let mut bytes = Vec::new();
    file.take(length).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != length {
        return Err(invalid("retained-copy listing changed during read"));
    }
    let journal = decode_log(&bytes)?;
    if journal.set_id != id {
        return Err(invalid("retained-copy listing set identity"));
    }
    // A Backup event alone is a pre-rename witness, not a committed location.
    Ok(journal
        .applied
        .values()
        .flat_map(|effect| effect.preserved.iter().cloned())
        .collect())
}

impl Progress {
    pub(crate) fn open(state: &Dir, id: &str, root: &Dir, base: &Manifest) -> Result<Self> {
        validate_id(id)?;
        let name = format!("applied-{id}.json");
        let root_identity = Identity::of(root.dir_metadata()?);
        let baseline_hash = hash(base)?;
        let stored = storage::read_optional_bounded(state, &name, MAX_LOG_BYTES)?;
        let mut record_may_exist = stored.is_some();
        let mut journal = match &stored {
            Some((bytes, _)) => decode_log(bytes)?,
            None => Journal {
                version: 2,
                set_id: id.into(),
                root: root_identity.clone(),
                baseline_hash: baseline_hash.clone(),
                applied: BTreeMap::new(),
                observations: BTreeMap::new(),
                pending: None,
                finishing: None,
            },
        };
        if journal.set_id != id || journal.root != root_identity {
            return Err(Error::Centeral(
                "applied sync recovery identity changed; recovery state retained".into(),
            ));
        }
        // Final baseline publication is authoritative before any overlay or
        // checkpoint. Failed prior removal cannot resurrect the older effects.
        if journal.finishing.as_ref() == Some(&baseline_hash) {
            clear(state, id)?;
            journal.applied.clear();
            journal.observations.clear();
            journal.pending = None;
            journal.finishing = None;
            journal.baseline_hash = baseline_hash.clone();
            record_may_exist = false;
        }
        if journal.baseline_hash != baseline_hash {
            return Err(Error::Centeral(
                "applied sync recovery baseline changed; recovery state retained".into(),
            ));
        }
        for (path, effect) in &journal.applied {
            if effect.before.as_ref() != base.entries.get(path) {
                return Err(Error::Centeral(
                    "applied sync recovery predecessor changed".into(),
                ));
            }
        }
        if let Some(pending) = &journal.pending
            && pending.effect.before.as_ref() != base.entries.get(&pending.path)
        {
            return Err(Error::Centeral(
                "pending sync recovery predecessor changed".into(),
            ));
        }
        let mut file_identity = None;
        let mut file_length = 0;
        if record_may_exist {
            let (old_bytes, metadata) = stored.as_ref().expect("existing record");
            // No retained file handle crosses replacement (including Windows).
            // This also resyncs a complete visible event whose old fsync failed.
            storage::append_sync(
                state,
                &name,
                metadata.dev(),
                metadata.ino(),
                old_bytes.len() as u64,
                &[],
            )?;
            let bytes = checkpoint(&journal)?;
            storage::atomic_write(state, &name, &bytes)?;
            let metadata = storage::read_name(state, &name)?.metadata()?;
            if metadata.len() != bytes.len() as u64 {
                return Err(invalid("checkpoint length changed"));
            }
            file_length = metadata.len();
            file_identity = Some(Identity::of(metadata));
        }
        Ok(Self {
            state: state.try_clone()?,
            name,
            journal,
            record_may_exist,
            append_ready: true,
            file_identity,
            file_length,
            next_sequence: 1,
            #[cfg(test)]
            log_limit: MAX_LOG_BYTES as u64,
        })
    }
    fn ensure_ready(&self) -> Result<()> {
        if !self.append_ready {
            return Err(Error::Centeral(
                "applied sync journal write failed; reopen before retrying a mutation".into(),
            ));
        }
        Ok(())
    }
    fn completion_room(event: &Event) -> Result<u64> {
        let size = |event: &Event| -> Result<u64> {
            Ok((FRAME_HEADER + serde_json::to_vec(event)?.len()) as u64)
        };
        let finish = size(&Event::Finish("f".repeat(64)))?;
        let commit = size(&Event::Commit)?.max(size(&Event::DiscardPending)?);
        let room = match event {
            Event::Begin(_) => {
                let backup = Event::Backup(Backup {
                    name: format!(".centeralsync-preserved-{}", "f".repeat(32)),
                    directory: Identity {
                        device: u64::MAX,
                        inode: u64::MAX,
                        directory: true,
                    },
                });
                size(&backup)? + commit + finish
            }
            Event::Backup(_) => commit + finish,
            Event::Finish(_) => 0,
            _ => finish,
        };
        Ok(room)
    }
    fn append(&mut self, event: Event) -> Result<()> {
        self.ensure_ready()?;
        validate_event(&self.journal, &event)?;
        let payload = serde_json::to_vec(&event)?;
        let framed = frame(self.next_sequence, &payload)?;
        let next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or_else(|| invalid("sequence overflow"))?;
        let initial = if self.record_may_exist {
            None
        } else {
            Some(checkpoint(&self.journal)?)
        };
        let old_length = initial
            .as_ref()
            .map_or(self.file_length, |bytes| bytes.len() as u64);
        let new_length = old_length
            .checked_add(framed.len() as u64)
            .ok_or_else(limit_error)?;
        let required = new_length
            .checked_add(Self::completion_room(&event)?)
            .ok_or_else(limit_error)?;
        #[cfg(test)]
        let limit = self.log_limit;
        #[cfg(not(test))]
        let limit = MAX_LOG_BYTES as u64;
        if required > limit {
            return Err(limit_error());
        }
        // Even a returned error can follow partial append or installed bytes.
        // Seal this object against another append until open replays/checkpoints.
        self.append_ready = false;
        self.record_may_exist = true;
        if let Some(mut bytes) = initial {
            bytes.extend_from_slice(&framed);
            storage::atomic_write(&self.state, &self.name, &bytes)?;
            let metadata = storage::read_name(&self.state, &self.name)?.metadata()?;
            if metadata.len() != new_length {
                return Err(invalid("initial journal length changed"));
            }
            self.file_identity = Some(Identity::of(metadata));
        } else {
            let identity = self
                .file_identity
                .as_ref()
                .ok_or_else(|| invalid("missing append identity"))?;
            storage::append_sync(
                &self.state,
                &self.name,
                identity.device,
                identity.inode,
                self.file_length,
                &framed,
            )?;
        }
        apply_event(&mut self.journal, event);
        self.file_length = new_length;
        self.next_sequence = next_sequence;
        self.append_ready = true;
        Ok(())
    }
    pub(crate) fn recover(&mut self, root: &Dir) -> Result<()> {
        self.ensure_ready()?;
        let Some(mut pending) = self.journal.pending.clone() else {
            return Ok(());
        };
        let current = identity_at(root, &pending.physical)?;
        let backup_present = if let Some(backup) = &pending.backup {
            let (parent, name) = storage::parent(root, &pending.physical, false)?;
            let directory = match parent.open_dir_nofollow(&backup.name) {
                Ok(directory) => Some(directory),
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && current == pending.original =>
                {
                    None
                }
                Err(error) => return Err(error.into()),
            };
            if let Some(directory) = directory {
                if Identity::of(directory.dir_metadata()?) != backup.directory {
                    return Err(Error::Centeral(
                        "applied sync backup directory identity changed".into(),
                    ));
                }
                match directory.symlink_metadata(name) {
                    Ok(metadata) => Some(Identity::of(metadata)) == pending.original,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                    Err(error) => return Err(error.into()),
                }
            } else {
                false
            }
        } else {
            false
        };
        let applied = match &pending.publication {
            Some(publication) => current.as_ref() == Some(publication),
            None => backup_present && current != pending.original,
        };
        if applied {
            #[cfg(unix)]
            {
                let (parent, _) = storage::parent(root, &pending.physical, false)?;
                if let Some(backup) = &pending.backup {
                    let directory = parent.open_dir_nofollow(&backup.name)?;
                    storage::sync_directory(&directory)?;
                }
                storage::sync_directory(&parent)?;
            }
            // Identity proves our move/publication. Later edits to that inode are
            // left untouched and compared with this applied baseline by scanning.
            return self.append(Event::Commit);
        } else if current != pending.original || pending.original.is_none() || backup_present {
            let message = format!(
                "cannot determine interrupted sync result for {}; retained files and recovery record need review",
                pending.physical
            );
            if backup_present {
                remember_backup(&mut pending);
                if let Some(location) = pending.effect.preserved.last() {
                    return Err(Error::Preserved {
                        message,
                        location: location.clone(),
                    });
                }
            }
            return Err(Error::Centeral(message));
        }
        self.append(Event::DiscardPending)
    }
    pub(crate) fn overlay(&self, base: &Manifest) -> Manifest {
        let mut effective = base.clone();
        for (path, effect) in &self.journal.applied {
            effective
                .entries
                .insert(path.clone(), effect.applied.clone());
        }
        effective
    }
    pub(crate) fn has_observation(&self, path: &str) -> bool {
        self.journal.observations.contains_key(path)
    }
    pub(crate) fn observe(
        &mut self,
        local: &mut Manifest,
        raw: &Manifest,
        base: &Manifest,
        origin: &str,
        now: u64,
    ) -> Result<()> {
        self.ensure_ready()?;
        let previous = self.journal.observations.clone();
        let mut observations = BTreeMap::new();
        for path in base
            .entries
            .keys()
            .chain(local.entries.keys())
            .chain(previous.keys())
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
        {
            let before = base.entries.get(&path);
            let retained = previous
                .get(&path)
                .filter(|observed| observed.before.as_ref() == before);
            let scanned = if retained.is_some() {
                raw.entries.get(&path).cloned()
            } else {
                local.entries.get(&path).cloned()
            };
            let entry = match (scanned, retained) {
                // An outgoing entry can be published before the final baseline
                // is saved. Retain that local intent so a later deletion or
                // reversion is not mistaken for an unchanged/remote-only path.
                // Stable content was normalized to the baseline before observe.
                (Some(current), None) if before != Some(&current) => current,
                (Some(current), Some(observed)) if same_content(&current, &observed.entry) => {
                    observed.entry.clone()
                }
                (Some(mut current), Some(observed)) => {
                    current.modified_ms = current
                        .modified_ms
                        .max(next_revision(observed.entry.modified_ms)?);
                    current
                }
                (None, Some(observed)) if observed.entry.deleted => observed.entry.clone(),
                (None, Some(observed)) => ManifestEntry {
                    content_hash: String::new(),
                    size: 0,
                    modified_ms: now.max(next_revision(observed.entry.modified_ms)?),
                    deleted: true,
                    origin: origin.into(),
                    chunks: 0,
                    object_key: None,
                },
                (None, None) if before.is_some_and(|entry| !entry.deleted) => ManifestEntry {
                    content_hash: String::new(),
                    size: 0,
                    modified_ms: now.max(next_revision(
                        before.expect("checked predecessor").modified_ms,
                    )?),
                    deleted: true,
                    origin: origin.into(),
                    chunks: 0,
                    object_key: None,
                },
                _ => continue,
            };
            validate_entry(&path, &entry)?;
            local.entries.insert(path.clone(), entry.clone());
            observations.insert(
                path,
                Observation {
                    before: before.cloned(),
                    entry,
                },
            );
        }
        if self.record_may_exist || !observations.is_empty() {
            self.append(Event::Observe(observations))?;
        }
        Ok(())
    }
    pub(crate) fn begin(
        &mut self,
        root: &Dir,
        path: &str,
        physical: &str,
        before: Option<&ManifestEntry>,
        entry: &ManifestEntry,
        publication: Option<Metadata>,
    ) -> Result<()> {
        self.ensure_ready()?;
        if self.journal.pending.is_some() {
            return Err(Error::Centeral(
                "an earlier sync mutation still needs recovery".into(),
            ));
        }
        validate_entry(path, entry)?;
        validate_path(physical)?;
        self.append(Event::Begin(Box::new(Pending {
            path: path.into(),
            physical: physical.into(),
            effect: Effect {
                before: before.cloned(),
                applied: entry.clone(),
                preserved: Vec::new(),
            },
            original: identity_at(root, physical)?,
            publication: publication.map(Identity::of),
            backup: None,
        })))
    }
    pub(crate) fn backup(&mut self, claim: &storage::Claim) -> Result<()> {
        let directory_path = claim
            .location
            .rsplit_once('/')
            .expect("claim contains directory")
            .0;
        let name = directory_path
            .rsplit('/')
            .next()
            .expect("claim directory")
            .to_owned();
        self.append(Event::Backup(Backup {
            name,
            directory: Identity::of(claim.dir.dir_metadata()?),
        }))
    }
    pub(crate) fn commit(&mut self) -> Result<()> {
        self.append(Event::Commit)
    }
    pub(crate) fn finish(&mut self, manifest: &Manifest) -> Result<()> {
        self.ensure_ready()?;
        if self.journal.pending.is_some() {
            return Err(Error::Centeral("sync mutation remains unresolved".into()));
        }
        if !self.record_may_exist {
            return Ok(());
        }
        self.append(Event::Finish(hash(manifest)?))
    }
    pub(crate) fn rewrite_preserved(&mut self, recase: &super::recase::Journal) -> Result<()> {
        self.append(Event::Rebase {
            old: recase.old.clone(),
            temporary: recase.temporary.clone(),
            new: recase.new.clone(),
        })
    }
    pub(crate) fn preserved(&self) -> Vec<String> {
        self.journal
            .applied
            .values()
            .flat_map(|effect| effect.preserved.iter().cloned())
            .collect()
    }
    pub(crate) fn clear(&self) -> Result<()> {
        self.ensure_ready()?;
        if self.record_may_exist {
            clear(&self.state, &self.journal.set_id)?;
        }
        Ok(())
    }
}
fn remember_backup(pending: &mut Pending) {
    if let Some(backup) = &pending.backup {
        let (parent, name) = pending
            .physical
            .rsplit_once('/')
            .unwrap_or(("", pending.physical.as_str()));
        let location = if parent.is_empty() {
            format!("{}/{name}", backup.name)
        } else {
            format!("{parent}/{}/{name}", backup.name)
        };
        if !pending.effect.preserved.contains(&location) {
            pending.effect.preserved.push(location);
        }
    }
}
pub(crate) fn clear(state: &Dir, id: &str) -> Result<()> {
    validate_id(id)?;
    storage::remove(state, &format!("applied-{id}.json"))?;
    #[cfg(unix)]
    storage::sync_directory(state)?;
    Ok(())
}

#[cfg(test)]
pub(super) fn decoded_journal_for_test(bytes: &[u8]) -> Result<serde_json::Value> {
    Ok(serde_json::to_value(decode_log(bytes)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const SET: &str = "0123456789abcdef0123456789abcdef";

    struct Fixture {
        root: Dir,
        state: Dir,
        _owned: tempfile::TempDir,
    }
    impl Fixture {
        fn new() -> Self {
            let owned = tempfile::tempdir().unwrap();
            let canonical = owned.path().canonicalize().unwrap();
            let root = storage::directory(&canonical.join("root"), true).unwrap();
            let state = storage::directory(&canonical.join("state"), true).unwrap();
            Self {
                _owned: owned,
                root,
                state,
            }
        }
        fn open(&self, baseline: &Manifest) -> Progress {
            Progress::open(&self.state, SET, &self.root, baseline).unwrap()
        }
    }
    fn entry(bytes: &[u8], time: u64) -> ManifestEntry {
        let content_hash = digest(bytes);
        ManifestEntry {
            content_hash: content_hash.clone(),
            size: bytes.len() as u64,
            modified_ms: time,
            deleted: false,
            origin: "a".into(),
            chunks: 1,
            object_key: Some(format!("{content_hash}-{}", super::super::CHUNK_SIZE)),
        }
    }
    fn tombstone(time: u64) -> ManifestEntry {
        ManifestEntry {
            content_hash: String::new(),
            size: 0,
            modified_ms: time,
            deleted: true,
            origin: "b".into(),
            chunks: 0,
            object_key: None,
        }
    }
    fn manifest(value: ManifestEntry) -> Manifest {
        Manifest {
            entries: BTreeMap::from([("a.txt".into(), value)]),
        }
    }

    #[test]
    fn idle_without_a_record_stays_absent_but_existing_records_finish() {
        let name = format!("applied-{SET}.json");
        for baseline in [Manifest::default(), manifest(entry(b"unchanged", 10))] {
            let fixture = Fixture::new();
            let mut progress = fixture.open(&baseline);
            let mut local = baseline.clone();
            progress
                .observe(&mut local, &baseline, &baseline, "b", 20)
                .unwrap();
            assert_eq!(local, baseline);
            assert!(
                storage::read_optional(&fixture.state, &name)
                    .unwrap()
                    .is_none()
            );
            progress.finish(&baseline).unwrap();
            assert!(
                storage::read_optional(&fixture.state, &name)
                    .unwrap()
                    .is_none()
            );
            progress.clear().unwrap();
            assert!(
                storage::read_optional(&fixture.state, &name)
                    .unwrap()
                    .is_none()
            );
        }

        // An existing empty framed checkpoint still requires the normal
        // finishing protocol; map emptiness does not prove file absence.
        let fixture = Fixture::new();
        let baseline = manifest(entry(b"old", 10));
        let empty = fixture.open(&baseline);
        storage::atomic_write(&fixture.state, &name, &checkpoint(&empty.journal).unwrap()).unwrap();
        drop(empty);
        let mut existing = fixture.open(&baseline);
        let mut local = baseline.clone();
        existing
            .observe(&mut local, &baseline, &baseline, "b", 20)
            .unwrap();
        let committed = manifest(entry(b"committed", 30));
        existing.finish(&committed).unwrap();
        let finishing = storage::read_optional(&fixture.state, &name)
            .unwrap()
            .unwrap();
        let journal = decode_log(&finishing).unwrap();
        assert_eq!(journal.finishing, Some(hash(&committed).unwrap()));
        drop(existing);
        drop(fixture.open(&baseline)); // No committed baseline yet: retain it.
        let retained = storage::read_optional(&fixture.state, &name)
            .unwrap()
            .unwrap();
        assert_eq!(decode_log(&retained).unwrap().finishing, journal.finishing);

        storage::atomic_write(
            &fixture.state,
            &format!("{SET}.json"),
            &serde_json::to_vec(&committed).unwrap(),
        )
        .unwrap();
        let saved: Manifest = serde_json::from_slice(
            &storage::read_optional(&fixture.state, &format!("{SET}.json"))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let mut recovered = fixture.open(&saved);
        assert!(
            storage::read_optional(&fixture.state, &name)
                .unwrap()
                .is_none()
        );
        let mut local = saved.clone();
        recovered
            .observe(&mut local, &saved, &saved, "b", 40)
            .unwrap();
        recovered.finish(&saved).unwrap();
        recovered.clear().unwrap();
        assert!(
            storage::read_optional(&fixture.state, &name)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn repeated_effect_preserves_current_then_missing_prior_backup_order() {
        let fixture = Fixture::new();
        let baseline = manifest(entry(b"original", 10));
        let mut progress = fixture.open(&baseline);
        let before = baseline.entries.get("a.txt").cloned();
        insert_effect(
            &mut progress.journal,
            "a.txt".into(),
            Effect {
                before: before.clone(),
                applied: tombstone(20),
                preserved: vec![
                    "old-a".into(),
                    "shared".into(),
                    "old-a".into(),
                    "old-b".into(),
                ],
            },
        );
        let latest = entry(b"latest remote", 30);
        insert_effect(
            &mut progress.journal,
            "a.txt".into(),
            Effect {
                before: before.clone(),
                applied: latest.clone(),
                preserved: vec!["new".into(), "shared".into(), "new".into()],
            },
        );
        assert_eq!(progress.overlay(&baseline), manifest(latest));
        assert_eq!(progress.journal.applied["a.txt"].before, before);
        assert_eq!(
            progress.preserved(),
            vec!["new", "shared", "new", "old-a", "old-b"]
        );
    }

    #[test]
    fn observed_delete_and_recreation_keep_their_first_revision_until_checkpoint() {
        let fixture = Fixture::new();
        let baseline = manifest(entry(b"old", 10));
        let absent = Manifest::default();
        let mut first = fixture.open(&baseline);
        let mut local = absent.clone();
        first
            .observe(&mut local, &absent, &baseline, "b", 20)
            .unwrap();
        let deleted = local.entries["a.txt"].clone();
        assert!(deleted.deleted);
        assert_eq!(deleted.modified_ms, 20);
        assert_eq!(
            first.overlay(&baseline),
            baseline,
            "observation is not publication"
        );
        drop(first);

        let mut retry = fixture.open(&baseline);
        let mut local = absent.clone();
        retry
            .observe(&mut local, &absent, &baseline, "b", 40)
            .unwrap();
        assert_eq!(local.entries["a.txt"], deleted);
        let remote = manifest(entry(b"remote recreation", 30));
        let (merged, _, _) = super::super::merge_manifests(&baseline, &local, &remote, "b", 40);
        assert_eq!(merged, remote, "retry cannot invent a newer local deletion");

        // Recreating even the original bytes is a new action after tracked absence.
        let raw = manifest(entry(b"old", 25));
        let mut normalized = raw.clone();
        super::super::preserve_unchanged_metadata(&mut normalized, &baseline).unwrap();
        assert_eq!(normalized, baseline);
        retry
            .observe(&mut normalized, &raw, &baseline, "b", 40)
            .unwrap();
        assert_eq!(normalized.entries["a.txt"].modified_ms, 25);
        drop(retry);
        let mut reopened = fixture.open(&baseline);
        let mut normalized = baseline.clone();
        reopened
            .observe(&mut normalized, &raw, &baseline, "b", 50)
            .unwrap();
        assert_eq!(normalized.entries["a.txt"].modified_ms, 25);
        let mut deleted_again = absent.clone();
        reopened
            .observe(&mut deleted_again, &absent, &baseline, "b", 60)
            .unwrap();
        assert_eq!(deleted_again.entries["a.txt"].modified_ms, 60);
        assert_eq!(reopened.overlay(&baseline), baseline);
    }

    #[test]
    fn moved_original_recovers_exact_applied_revision_and_retires_after_final_save() {
        let fixture = Fixture::new();
        storage::atomic_write(&fixture.root, "a.txt", b"old").unwrap();
        let baseline = manifest(entry(b"old", 10));
        let applied = tombstone(20);
        let mut progress = fixture.open(&baseline);
        progress
            .begin(
                &fixture.root,
                "a.txt",
                "a.txt",
                baseline.entries.get("a.txt"),
                &applied,
                None,
            )
            .unwrap();
        let claim = storage::claim_with(&fixture.root, "a.txt", "", false, |claim| {
            progress.backup(claim)
        })
        .unwrap();
        drop(progress); // Interruption after the actual rename, before commit.
        let mut recovered = fixture.open(&baseline);
        recovered.recover(&fixture.root).unwrap();
        assert_eq!(recovered.overlay(&baseline), manifest(applied));
        assert_eq!(recovered.preserved(), vec![claim.location.clone()]);
        assert_eq!(
            storage::read_optional(&claim.dir, "a.txt")
                .unwrap()
                .unwrap(),
            b"old"
        );

        // A genuinely later local recreation remains physical user data.
        storage::atomic_write(&fixture.root, "a.txt", b"new local").unwrap();
        let committed = manifest(entry(b"new local", 40));
        recovered.finish(&committed).unwrap();
        storage::atomic_write(
            &fixture.state,
            &format!("{SET}.json"),
            &serde_json::to_vec(&committed).unwrap(),
        )
        .unwrap();
        drop(recovered); // Final baseline saved, journal removal interrupted.
        let saved: Manifest = serde_json::from_slice(
            &storage::read_optional(&fixture.state, &format!("{SET}.json"))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let reopened = fixture.open(&saved);
        assert_eq!(reopened.overlay(&saved), committed);
        assert!(
            storage::read_optional(&fixture.state, &format!("applied-{SET}.json"))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            storage::read_optional(&fixture.root, "a.txt")
                .unwrap()
                .unwrap(),
            b"new local"
        );
        assert_eq!(
            storage::read_optional(&claim.dir, "a.txt")
                .unwrap()
                .unwrap(),
            b"old"
        );
    }

    #[test]
    fn pending_publication_uses_identity_and_retains_ambiguous_absence() {
        let fixture = Fixture::new();
        let baseline = Manifest::default();
        let applied = entry(b"download", 20);
        let mut stage = storage::Temporary::new(&fixture.root).unwrap();
        stage.file.as_mut().unwrap().write_all(b"download").unwrap();
        let publication = stage.file.as_ref().unwrap().metadata().unwrap();
        let mut progress = fixture.open(&baseline);
        progress
            .begin(
                &fixture.root,
                "a.txt",
                "a.txt",
                None,
                &applied,
                Some(publication),
            )
            .unwrap();
        assert!(matches!(
            progress.finish(&baseline),
            Err(Error::Centeral(message)) if message == "sync mutation remains unresolved"
        ));
        stage.publish("a.txt").unwrap();
        drop(progress);
        // An in-place editor preserves our inode while changing its bytes.
        fixture.root.write("a.txt", b"later local edit").unwrap();
        let mut recovered = fixture.open(&baseline);
        recovered.recover(&fixture.root).unwrap();
        assert_eq!(recovered.overlay(&baseline), manifest(applied.clone()));
        assert_eq!(
            storage::read_optional(&fixture.root, "a.txt")
                .unwrap()
                .unwrap(),
            b"later local edit"
        );
        recovered.clear().unwrap();
        fixture.root.remove_file("a.txt").unwrap();

        let mut stage = storage::Temporary::new(&fixture.root).unwrap();
        stage.file.as_mut().unwrap().write_all(b"download").unwrap();
        let mut progress = fixture.open(&baseline);
        progress
            .begin(
                &fixture.root,
                "a.txt",
                "a.txt",
                None,
                &applied,
                Some(stage.file.as_ref().unwrap().metadata().unwrap()),
            )
            .unwrap();
        stage.publish("a.txt").unwrap();
        fixture.root.remove_file("a.txt").unwrap(); // User deletion before committed evidence.
        drop(progress);
        let before = storage::read_optional(&fixture.state, &format!("applied-{SET}.json"))
            .unwrap()
            .unwrap();
        let mut ambiguous = fixture.open(&baseline);
        // Open checkpoints the validated history; compare retained state across
        // normalization, then require failed recovery to leave those bytes intact.
        let normalized = journal_bytes(&fixture);
        assert_eq!(
            serde_json::to_value(decode_log(&before).unwrap()).unwrap(),
            serde_json::to_value(decode_log(&normalized).unwrap()).unwrap()
        );
        assert!(
            ambiguous
                .recover(&fixture.root)
                .unwrap_err()
                .to_string()
                .contains("cannot determine interrupted sync result")
        );
        assert_eq!(
            storage::read_optional(&fixture.state, &format!("applied-{SET}.json"))
                .unwrap()
                .unwrap(),
            normalized
        );
        assert_eq!(ambiguous.overlay(&baseline), baseline);
        assert!(
            storage::read_optional(&fixture.root, "a.txt")
                .unwrap()
                .is_none()
        );

        let foreign = Fixture::new();
        assert!(Progress::open(&fixture.state, SET, &foreign.root, &baseline).is_err());
        assert!(
            Progress::open(
                &fixture.state,
                SET,
                &fixture.root,
                &manifest(entry(b"other", 30))
            )
            .is_err()
        );
    }

    fn journal_bytes(fixture: &Fixture) -> Vec<u8> {
        storage::read_optional(&fixture.state, &format!("applied-{SET}.json"))
            .unwrap()
            .unwrap()
    }
    fn replace_journal(fixture: &Fixture, bytes: &[u8]) {
        storage::atomic_write(&fixture.state, &format!("applied-{SET}.json"), bytes).unwrap();
    }
    fn recorded_download(
        fixture: &Fixture,
        progress: &mut Progress,
        path: &str,
        before: Option<&ManifestEntry>,
        bytes: &[u8],
        revision: u64,
    ) -> ManifestEntry {
        let value = entry(bytes, revision);
        let (parent, name) = storage::parent(&fixture.root, path, true).unwrap();
        let mut stage = storage::Temporary::new(&parent).unwrap();
        stage.file.as_mut().unwrap().write_all(bytes).unwrap();
        let publication = stage.file.as_ref().unwrap().metadata().unwrap();
        progress
            .begin(&fixture.root, path, path, before, &value, Some(publication))
            .unwrap();
        let claim = if identity_at(&fixture.root, path).unwrap().is_some() {
            let prefix = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            Some(
                storage::claim_with(&parent, &name, prefix, false, |claim| {
                    progress.backup(claim)
                })
                .unwrap(),
            )
        } else {
            None
        };
        stage.publish(&name).unwrap();
        progress.commit().unwrap();
        drop(claim);
        value
    }

    #[test]
    fn framed_journal_write_bytes_scale_linearly_and_replay_all_effects() {
        fn measured(files: usize) -> u64 {
            let fixture = Fixture::new();
            let base = Manifest::default();
            let recorder = storage::durability_writes::Recorder::start();
            let mut progress = fixture.open(&base);
            let mut expected = Manifest::default();
            for index in 0..files {
                let path = format!("file-{index:04}.bin");
                let value = recorded_download(&fixture, &mut progress, &path, None, &[7; 64], 20);
                expected.entries.insert(path, value);
            }
            progress.finish(&expected).unwrap();
            drop(progress);
            let recovered = fixture.open(&base);
            assert_eq!(recovered.overlay(&base), expected);
            for path in expected.entries.keys() {
                assert_eq!(fixture.root.read(path).unwrap(), vec![7; 64]);
            }
            recovered.clear().unwrap();
            let written = recorder.bytes();
            drop(recorder);
            assert!(
                storage::read_optional(&fixture.state, &format!("applied-{SET}.json"))
                    .unwrap()
                    .is_none()
            );
            written
        }
        let small = measured(32);
        let large = measured(128);
        assert!(small > 0);
        // Counts every actual atomic/append buffer, including the reopen
        // checkpoint, not merely final file size. Whole-map rewrites are ~16x.
        assert!(large > small * 3, "small={small} large={large}");
        assert!(large < small * 5, "small={small} large={large}");
    }

    #[test]
    fn torn_begin_backup_and_commit_preserve_previous_effects_and_actual_files() {
        for phase in ["begin", "backup", "commit"] {
            let fixture = Fixture::new();
            fixture.root.write("a.txt", b"original").unwrap();
            let baseline = manifest(entry(b"original", 10));
            let mut progress = fixture.open(&baseline);
            let first = recorded_download(
                &fixture,
                &mut progress,
                "a.txt",
                baseline.entries.get("a.txt"),
                b"first",
                20,
            );
            let first_preserved = progress.preserved();
            assert_eq!(first_preserved.len(), 1);
            let mut stage = storage::Temporary::new(&fixture.root).unwrap();
            stage.file.as_mut().unwrap().write_all(b"second").unwrap();
            let next = entry(b"second", 30);
            let mut prefix = journal_bytes(&fixture);
            progress
                .begin(
                    &fixture.root,
                    "a.txt",
                    "a.txt",
                    baseline.entries.get("a.txt"),
                    &next,
                    Some(stage.file.as_ref().unwrap().metadata().unwrap()),
                )
                .unwrap();
            if phase == "backup" {
                prefix = journal_bytes(&fixture);
                let stopped = storage::claim_with(&fixture.root, "a.txt", "", false, |claim| {
                    progress.backup(claim)?;
                    Err(Error::Centeral("test stop before rename".into()))
                });
                assert!(stopped.is_err());
            } else if phase == "commit" {
                let claim = storage::claim_with(&fixture.root, "a.txt", "", false, |claim| {
                    progress.backup(claim)
                })
                .unwrap();
                stage.publish("a.txt").unwrap();
                prefix = journal_bytes(&fixture);
                progress.commit().unwrap();
                drop(claim);
            } else {
                drop(stage);
            }
            let completed = journal_bytes(&fixture);
            let torn_length = prefix.len() + (completed.len() - prefix.len()) / 2;
            drop(progress);
            replace_journal(&fixture, &completed[..torn_length]);
            let mut recovered = fixture.open(&baseline);
            recovered.recover(&fixture.root).unwrap();
            let expected = if phase == "commit" { next } else { first };
            assert_eq!(recovered.overlay(&baseline), manifest(expected));
            assert_eq!(
                fixture.root.read("a.txt").unwrap(),
                if phase == "commit" {
                    b"second".to_vec()
                } else {
                    b"first".to_vec()
                }
            );
            assert_eq!(fixture.root.read(&first_preserved[0]).unwrap(), b"original");
            if phase == "commit" {
                let preserved = recovered.preserved();
                assert_eq!(preserved.len(), 2);
                assert!(
                    preserved
                        .iter()
                        .any(|path| fixture.root.read(path).unwrap() == b"first")
                );
            }
            drop(recovered);
            let first_checkpoint = {
                let reopened = fixture.open(&baseline);
                drop(reopened);
                journal_bytes(&fixture)
            };
            for _ in 0..3 {
                drop(fixture.open(&baseline));
                assert_eq!(journal_bytes(&fixture), first_checkpoint);
            }
        }
    }

    #[test]
    fn complete_corruption_is_retained_even_after_a_matching_finish() {
        let fixture = Fixture::new();
        let baseline = Manifest::default();
        let mut progress = fixture.open(&baseline);
        progress.append(Event::Observe(BTreeMap::new())).unwrap();
        let before_finish = journal_bytes(&fixture);
        progress.finish(&baseline).unwrap();
        let valid = journal_bytes(&fixture);
        let sequence = progress.next_sequence;
        drop(progress);
        let event = serde_json::to_vec(&Event::Finish(hash(&baseline).unwrap())).unwrap();
        let frame_bytes = frame(sequence, &event).unwrap();
        let mut cases = Vec::new();
        let mut bad = valid.clone();
        let mut payload_bad = frame_bytes.clone();
        *payload_bad.last_mut().unwrap() ^= 1;
        bad.extend(payload_bad);
        cases.push(bad);
        let mut bad = valid.clone();
        bad.extend(frame(sequence + 1, &event).unwrap());
        cases.push(bad);
        let mut bad = valid.clone();
        bad.extend(frame(sequence, &serde_json::to_vec(&Event::Commit).unwrap()).unwrap());
        cases.push(bad);
        let mut bad = valid.clone();
        let mut short = frame_bytes[..8].to_vec();
        short[4] ^= 1;
        bad.extend(short);
        cases.push(bad);
        let mut bad = valid.clone();
        let mut header = frame_bytes[..FRAME_HEADER].to_vec();
        header[20] = b'z';
        let checksum = digest(&header[..84]);
        header[84..].copy_from_slice(checksum.as_bytes());
        bad.extend(header);
        cases.push(bad);
        // Corrupt an earlier complete payload while retaining the later Finish.
        let mut bad = valid.clone();
        bad[before_finish.len() - 1] ^= 1;
        cases.push(bad);
        for bad in cases {
            replace_journal(&fixture, &bad);
            assert!(Progress::open(&fixture.state, SET, &fixture.root, &baseline).is_err());
            assert_eq!(journal_bytes(&fixture), bad);
        }
        // A valid EOF prefix, unlike the corrupt complete frames, can retire.
        let mut torn = valid;
        torn.extend(&frame_bytes[..FRAME_HEADER + 3]);
        replace_journal(&fixture, &torn);
        drop(fixture.open(&baseline));
        assert!(
            storage::read_optional(&fixture.state, &format!("applied-{SET}.json"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn failed_baseline_save_allows_a_later_finish_and_then_retires() {
        let fixture = Fixture::new();
        let baseline = Manifest::default();
        let mut progress = fixture.open(&baseline);
        let first = recorded_download(&fixture, &mut progress, "a.txt", None, b"first", 20);
        progress.finish(&manifest(first)).unwrap();
        drop(progress); // The final manifest has not been saved.
        let mut retry = fixture.open(&baseline);
        let second = recorded_download(&fixture, &mut retry, "a.txt", None, b"second", 30);
        let committed = manifest(second);
        retry.finish(&committed).unwrap();
        storage::atomic_write(
            &fixture.state,
            &format!("{SET}.json"),
            &serde_json::to_vec(&committed).unwrap(),
        )
        .unwrap();
        drop(retry); // Removal interrupted after the real baseline write.
        let saved: Manifest = serde_json::from_slice(
            &storage::read_optional(&fixture.state, &format!("{SET}.json"))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let reopened = fixture.open(&saved);
        assert_eq!(reopened.overlay(&saved), committed);
        assert_eq!(fixture.root.read("a.txt").unwrap(), b"second");
        assert!(
            storage::read_optional(&fixture.state, &format!("applied-{SET}.json"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn recase_replay_and_inverse_moves_keep_preserved_bytes_and_logical_keys() {
        let fixture = Fixture::new();
        fixture.root.create_dir("Docs").unwrap();
        fixture.root.write("Docs/a.txt", b"original").unwrap();
        let baseline = Manifest {
            entries: BTreeMap::from([("Docs/a.txt".into(), entry(b"original", 10))]),
        };
        let mut progress = fixture.open(&baseline);
        progress
            .begin(
                &fixture.root,
                "Docs/a.txt",
                "Docs/a.txt",
                baseline.entries.get("Docs/a.txt"),
                &tombstone(20),
                None,
            )
            .unwrap();
        let (parent, name) = storage::parent(&fixture.root, "Docs/a.txt", false).unwrap();
        let claim = storage::claim_with(&parent, &name, "Docs", false, |claim| {
            progress.backup(claim)
        })
        .unwrap();
        progress.commit().unwrap();
        drop(claim);
        drop(parent);
        for (index, (old, new)) in [("Docs", "docs"), ("docs", "Docs"), ("Docs", "docs")]
            .into_iter()
            .enumerate()
        {
            let name = format!("recase-{SET}.json");
            let recase = super::super::recase::Journal::begin(
                &fixture.root,
                &fixture.state,
                &name,
                old.into(),
                new.into(),
            )
            .unwrap();
            recase.complete(&fixture.root).unwrap();
            progress.rewrite_preserved(&recase).unwrap();
            if index == 0 {
                drop(progress); // Event synced, recase clear interrupted.
                progress = fixture.open(&baseline);
                progress.rewrite_preserved(&recase).unwrap();
            }
            super::super::recase::clear(&fixture.state, &name).unwrap();
            let locations = progress.preserved();
            assert_eq!(locations.len(), 1);
            assert!(locations[0].starts_with(&format!("{new}/")));
            assert_eq!(fixture.root.read(&locations[0]).unwrap(), b"original");
            assert!(progress.overlay(&baseline).entries["Docs/a.txt"].deleted);
        }
    }

    #[test]
    fn begin_reserves_completion_room_and_failed_append_requires_reopen() {
        let fixture = Fixture::new();
        let baseline = Manifest::default();
        let mut progress = fixture.open(&baseline);
        let mut stage = storage::Temporary::new(&fixture.root).unwrap();
        stage.file.as_mut().unwrap().write_all(b"new").unwrap();
        let value = entry(b"new", 20);
        let pending = Pending {
            path: "a.txt".into(),
            physical: "a.txt".into(),
            effect: Effect {
                before: None,
                applied: value.clone(),
                preserved: Vec::new(),
            },
            original: None,
            publication: Some(Identity::of(
                stage.file.as_ref().unwrap().metadata().unwrap(),
            )),
            backup: None,
        };
        let event = Event::Begin(Box::new(pending));
        let exact_begin = checkpoint(&progress.journal).unwrap().len() as u64
            + frame(1, &serde_json::to_vec(&event).unwrap())
                .unwrap()
                .len() as u64;
        let reserve = Progress::completion_room(&event).unwrap();
        progress.log_limit = exact_begin;
        assert!(progress.append(event).is_err());
        assert!(progress.journal.pending.is_none());
        assert!(identity_at(&fixture.root, "a.txt").unwrap().is_none());
        assert!(
            storage::read_optional(&fixture.state, &format!("applied-{SET}.json"))
                .unwrap()
                .is_none()
        );
        progress.log_limit = exact_begin + reserve;
        progress
            .begin(
                &fixture.root,
                "a.txt",
                "a.txt",
                None,
                &value,
                Some(stage.file.as_ref().unwrap().metadata().unwrap()),
            )
            .unwrap();
        stage.publish("a.txt").unwrap();
        progress.commit().unwrap();
        progress.finish(&manifest(value)).unwrap();
        assert!(progress.file_length <= progress.log_limit);
        // Capacity is no longer the injected failure; exercise the actual
        // retained-inode check against a replaced journal path.
        progress.log_limit = MAX_LOG_BYTES as u64;
        // A real path replacement invalidates the retained append identity.
        let bytes = journal_bytes(&fixture);
        replace_journal(&fixture, &bytes);
        assert!(progress.append(Event::Observe(BTreeMap::new())).is_err());
        assert!(!progress.append_ready);
        assert!(progress.finish(&baseline).is_err());
        assert_eq!(journal_bytes(&fixture), bytes);
        drop(progress);
        let reopened = fixture.open(&baseline);
        assert!(reopened.append_ready);
        assert_eq!(fixture.root.read("a.txt").unwrap(), b"new");
    }
}
