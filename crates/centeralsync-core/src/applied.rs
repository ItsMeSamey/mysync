//! Retry metadata records observed actions, never a planned whole-manifest commit.
use super::{
    Error, Manifest, ManifestEntry, Result, digest, is_hex, next_revision, storage,
    validate_entry_metadata, validate_id, validate_path,
};
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::{Dir, Metadata};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, BufWriter, Read, Write};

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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
enum Mutation {
    DeleteLocal,
    Record(Option<Metadata>),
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
    let (_, hash) = json_digest_to(std::io::sink(), manifest, u64::MAX)?;
    Ok(hex::encode(hash))
}
fn validate_entry(path: &str, entry: &ManifestEntry) -> Result<()> {
    validate_path(path)?;
    validate_entry_metadata(path, entry)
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
const STREAM_BUFFER: usize = 32 * 1024;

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

fn json_error(error: serde_json::Error) -> Error {
    if error.is_io() {
        Error::Io(error.into())
    } else {
        Error::State(error)
    }
}

/// Measure and hash exactly serde's existing JSON encoding, with fixed scratch
/// space. Buffer before hashing so tiny serializer writes do not each hash.
fn json_digest_to(
    writer: impl Write,
    value: &impl Serialize,
    limit: u64,
) -> Result<(u64, [u8; 32])> {
    struct HashWriter<W> {
        inner: W,
        hash: Sha256,
        length: u64,
        limit: u64,
        exceeded: bool,
    }
    impl<W: Write> Write for HashWriter<W> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() as u64 > self.limit - self.length {
                self.exceeded = true;
                return Err(std::io::Error::other(
                    "serialized journal exceeds its measured limit",
                ));
            }
            let written = self.inner.write(bytes)?;
            self.hash.update(&bytes[..written]);
            self.length += written as u64;
            Ok(written)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }
    let mut hashed = HashWriter {
        inner: writer,
        hash: Sha256::new(),
        length: 0,
        limit,
        exceeded: false,
    };
    let mut buffered = BufWriter::with_capacity(STREAM_BUFFER, &mut hashed);
    let result = serde_json::to_writer(&mut buffered, value)
        .map_err(json_error)
        .and_then(|()| buffered.flush().map_err(Error::from));
    drop(buffered.into_parts());
    if hashed.exceeded {
        return Err(limit_error());
    }
    result?;
    Ok((hashed.length, hashed.hash.finalize().into()))
}

fn reserve_bounded_buffer(buffer: &mut Vec<u8>, length: usize, limit: usize) {
    debug_assert!(length <= limit);
    if buffer.capacity() < length {
        let capacity = length.max(buffer.capacity().saturating_mul(2)).min(limit);
        buffer.reserve_exact(capacity - buffer.len());
    }
}

struct FrameBuffer {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}
impl FrameBuffer {
    #[cfg(test)]
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            exceeded: false,
        }
    }
}
impl Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            self.exceeded = true;
            return Err(std::io::Error::other(
                "serialized journal exceeds its frame limit",
            ));
        }
        let length = self.bytes.len() + bytes.len();
        reserve_bounded_buffer(&mut self.bytes, length, self.limit);
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct FramePlan {
    frame: Vec<u8>,
}
impl FramePlan {
    fn new(sequence: u64, value: &impl Serialize) -> Result<Self> {
        // Serialize directly after the reserved header so a prepared frame can
        // be appended with one write, without a second buffer or payload copy.
        let mut buffer = FrameBuffer {
            bytes: vec![0; FRAME_HEADER],
            limit: FRAME_HEADER + MAX_FRAME_BYTES,
            exceeded: false,
        };
        let serialized = serde_json::to_writer(&mut buffer, value);
        if buffer.exceeded {
            return Err(limit_error());
        }
        serialized.map_err(json_error)?;
        let (header, encoded) = buffer.bytes.split_at_mut(FRAME_HEADER);
        header[..4].copy_from_slice(b"APF2");
        header[4..12].copy_from_slice(&sequence.to_le_bytes());
        header[12..20].copy_from_slice(&(encoded.len() as u64).to_le_bytes());
        header[20..84].copy_from_slice(digest(encoded).as_bytes());
        let checksum = digest(&header[..84]);
        header[84..].copy_from_slice(checksum.as_bytes());
        Ok(Self {
            frame: buffer.bytes,
        })
    }
    fn bytes(&self) -> u64 {
        self.frame.len() as u64
    }
    fn write(&self, writer: &mut dyn Write) -> Result<()> {
        writer.write_all(&self.frame)?;
        Ok(())
    }
}

fn write_checkpoint(writer: &mut dyn Write, plan: &FramePlan) -> Result<()> {
    writer.write_all(MAGIC)?;
    plan.write(writer)
}

fn read_frame<T: DeserializeOwned>(
    reader: &mut impl Read,
    remaining: &mut u64,
    sequence: u64,
    scratch: &mut Vec<u8>,
) -> Result<Option<T>> {
    let mut header = [0; FRAME_HEADER];
    let count = (*remaining).min(FRAME_HEADER as u64) as usize;
    reader.read_exact(&mut header[..count])?;
    *remaining -= count as u64;
    if count < FRAME_HEADER {
        let magic_len = count.min(4);
        if header[..magic_len] != b"APF2"[..magic_len] {
            return Err(invalid("frame magic"));
        }
        let sequence_len = count.saturating_sub(4).min(8);
        if count > 4 && header[4..4 + sequence_len] != sequence.to_le_bytes()[..sequence_len] {
            return Err(invalid("frame sequence"));
        }
        return Ok(None);
    }
    if &header[..4] != b"APF2"
        || header[4..12] != sequence.to_le_bytes()
        || &header[84..] != digest(&header[..84]).as_bytes()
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
    if length > *remaining {
        // Discard only the actual incomplete EOF tail, without allocating its
        // declared size. The outer reader still checks the observed file length.
        let consumed = std::io::copy(&mut reader.take(*remaining), &mut std::io::sink())?;
        if consumed != *remaining {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
        }
        *remaining = 0;
        return Ok(None);
    }
    reserve_bounded_buffer(scratch, length as usize, MAX_FRAME_BYTES);
    scratch.resize(length as usize, 0);
    reader.read_exact(scratch)?;
    if &header[20..84] != digest(scratch).as_bytes() {
        return Err(invalid("frame payload checksum"));
    }
    *remaining -= length;
    Ok(Some(serde_json::from_slice(scratch).map_err(json_error)?))
}

fn decode_log_reader(mut reader: impl Read, length: u64) -> Result<Journal> {
    if length > MAX_LOG_BYTES as u64 {
        return Err(limit_error());
    }
    if length < MAGIC.len() as u64 {
        return Err(invalid("missing framed checkpoint"));
    }
    let mut magic = [0; MAGIC.len()];
    reader.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("missing framed checkpoint"));
    }
    let mut remaining = length - MAGIC.len() as u64;
    let mut scratch = Vec::new();
    let mut journal: Journal = read_frame(&mut reader, &mut remaining, 0, &mut scratch)?
        .ok_or_else(|| invalid("incomplete atomic checkpoint"))?;
    validate_journal(&journal)?;
    let mut sequence = 1u64;
    while remaining != 0 {
        let Some(event) = read_frame(&mut reader, &mut remaining, sequence, &mut scratch)? else {
            break;
        };
        validate_event(&journal, &event)?;
        apply_event(&mut journal, event);
        sequence = sequence
            .checked_add(1)
            .ok_or_else(|| invalid("sequence overflow"))?;
    }
    // Replay storage is released before the caller encodes its checkpoint.
    drop(scratch);
    Ok(journal)
}

// Keep the pre-streaming codec as an independent byte/replay oracle in tests.
#[cfg(test)]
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
#[cfg(test)]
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
#[cfg(test)]
fn checkpoint(journal: &Journal) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(journal)?;
    let mut bytes = MAGIC.to_vec();
    bytes.extend(frame(0, &payload)?);
    Ok(bytes)
}
#[cfg(test)]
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
    let Some((journal, _)) = storage::read_optional_bounded_with(
        state,
        &format!("applied-{id}.json"),
        MAX_LOG_BYTES,
        |reader, length| decode_log_reader(reader, length),
    )?
    else {
        return Ok(false);
    };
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
    let Some((journal, _)) = storage::read_optional_bounded_with(
        state,
        &format!("applied-{id}.json"),
        MAX_LOG_BYTES,
        |reader, length| decode_log_reader(reader, length),
    )?
    else {
        return Ok(());
    };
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
    let mut reader = BufReader::with_capacity(STREAM_BUFFER, file.take(length));
    let decoded = decode_log_reader(&mut reader, length);
    std::io::copy(&mut reader, &mut std::io::sink())?;
    if reader.get_ref().limit() != 0 {
        return Err(invalid("retained-copy listing changed during read"));
    }
    let journal = decoded?;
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
        let stored =
            storage::read_optional_bounded_with(state, &name, MAX_LOG_BYTES, |reader, length| {
                decode_log_reader(reader, length)
            })?;
        let mut record_may_exist = stored.is_some();
        let (mut journal, stored_metadata) = match stored {
            Some((journal, metadata)) => (journal, Some(metadata)),
            None => (
                Journal {
                    version: 2,
                    set_id: id.into(),
                    root: root_identity.clone(),
                    baseline_hash: baseline_hash.clone(),
                    applied: BTreeMap::new(),
                    observations: BTreeMap::new(),
                    pending: None,
                    finishing: None,
                },
                None,
            ),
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
            let metadata = stored_metadata.as_ref().expect("existing record");
            // No retained file handle crosses replacement (including Windows).
            // This also resyncs a complete visible event whose old fsync failed.
            storage::append_sync(
                state,
                &name,
                metadata.dev(),
                metadata.ino(),
                metadata.len(),
                &[],
            )?;
            let plan = FramePlan::new(0, &journal)?;
            let length = MAGIC.len() as u64 + plan.bytes();
            storage::atomic_write_with(state, &name, |writer| write_checkpoint(writer, &plan))?;
            let metadata = storage::read_name(state, &name)?.metadata()?;
            if metadata.len() != length {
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
        if matches!(event, Event::Finish(_)) {
            return Ok(0);
        }
        // Only lengths are needed for these small, fixed completion templates.
        // Measure once without frame hashing or per-append streaming buffers.
        static LENGTHS: std::sync::LazyLock<(u64, u64, u64)> = std::sync::LazyLock::new(|| {
            let size = |event: &Event| {
                FRAME_HEADER as u64
                    + serde_json::to_vec(event)
                        .expect("fixed completion event serializes")
                        .len() as u64
            };
            let finish = size(&Event::Finish("f".repeat(64)));
            let commit = size(&Event::Commit).max(size(&Event::DiscardPending));
            let backup = size(&Event::Backup(Backup {
                name: format!(".centeralsync-preserved-{}", "f".repeat(32)),
                directory: Identity {
                    device: u64::MAX,
                    inode: u64::MAX,
                    directory: true,
                },
            }));
            (finish, commit, backup)
        });
        let (finish, commit, backup) = *LENGTHS;
        let room = match event {
            Event::Begin(_) => backup + commit + finish,
            Event::Backup(_) => commit + finish,
            _ => finish,
        };
        Ok(room)
    }
    fn append(&mut self, event: Event) -> Result<()> {
        self.ensure_ready()?;
        validate_event(&self.journal, &event)?;
        let framed = FramePlan::new(self.next_sequence, &event)?;
        let next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or_else(|| invalid("sequence overflow"))?;
        let initial = if self.record_may_exist {
            None
        } else {
            Some(FramePlan::new(0, &self.journal)?)
        };
        let old_length = initial
            .as_ref()
            .map_or(self.file_length, |plan| MAGIC.len() as u64 + plan.bytes());
        let new_length = old_length
            .checked_add(framed.bytes())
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
        if let Some(initial) = initial {
            storage::atomic_write_with(&self.state, &self.name, |writer| {
                write_checkpoint(writer, &initial)?;
                framed.write(writer)
            })?;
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
                &framed.frame,
            )?;
        }
        drop(framed);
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
        // A deletion moves the target only after Backup is durable. With
        // Begin alone, a missing or replaced file belongs to the next scan.
        if pending.publication.is_none() && pending.backup.is_none() {
            return self.append(Event::DiscardPending);
        }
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
    pub(crate) fn overlay<'a>(&self, base: &'a Manifest) -> Cow<'a, Manifest> {
        if self.journal.applied.is_empty() {
            return Cow::Borrowed(base);
        }
        let mut effective = base.clone();
        for (path, effect) in &self.journal.applied {
            effective
                .entries
                .insert(path.clone(), effect.applied.clone());
        }
        Cow::Owned(effective)
    }
    /// Preserve only raw entries that observe will read after normalization.
    /// Missing entries remain absent, including retained local deletions.
    pub(crate) fn raw_observations(&self, raw: &Manifest, base: &Manifest) -> Manifest {
        Manifest {
            entries: self
                .journal
                .observations
                .iter()
                .filter(|(path, observed)| observed.before.as_ref() == base.entries.get(*path))
                .filter_map(|(path, _)| {
                    raw.entries
                        .get(path)
                        .map(|entry| (path.clone(), entry.clone()))
                })
                .collect(),
        }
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
        let previous = &self.journal.observations;
        let mut observations = BTreeMap::new();
        // Walk the same raw-key union without cloning every input key. Each
        // path is visited once, so later reads cannot see an earlier update.
        let prepared = (|| -> Result<()> {
            let mut base_entries = base.entries.iter().peekable();
            let mut local_entries = local.entries.iter_mut().peekable();
            let mut previous_entries = previous.iter().peekable();
            // Production raw observations are a subset of the retained paths.
            // Keep point lookups for callers supplying a larger raw snapshot.
            let mut raw_entries =
                (raw.entries.len() <= previous.len()).then(|| raw.entries.iter().peekable());
            while let Some(path) = [
                base_entries.peek().map(|(path, _)| *path),
                local_entries.peek().map(|(path, _)| *path),
                previous_entries.peek().map(|(path, _)| *path),
            ]
            .into_iter()
            .flatten()
            .min()
            {
                let before = base_entries
                    .next_if(|(key, _)| *key == path)
                    .map(|(_, entry)| entry);
                let slot = local_entries
                    .next_if(|(key, _)| *key == path)
                    .map(|(_, entry)| entry);
                let retained = previous_entries
                    .next_if(|(key, _)| *key == path)
                    .map(|(_, observed)| observed)
                    .filter(|observed| observed.before.as_ref() == before);
                let scanned = if retained.is_some() {
                    if let Some(rows) = &mut raw_entries {
                        while rows.peek().is_some_and(|(key, _)| *key < path) {
                            rows.next();
                        }
                        rows.next_if(|(key, _)| *key == path)
                            .map(|(_, entry)| entry)
                    } else {
                        raw.entries.get(path)
                    }
                } else {
                    slot.as_deref()
                };
                let entry = match (scanned, retained) {
                    // An outgoing entry can be published before the final baseline
                    // is saved. Retain that local intent so a later deletion or
                    // reversion is not mistaken for an unchanged/remote-only path.
                    // Stable content was normalized to the baseline before observe.
                    (Some(current), None) if before != Some(current) => current.clone(),
                    (Some(current), Some(observed)) if same_content(current, &observed.entry) => {
                        observed.entry.clone()
                    }
                    (Some(current), Some(observed)) => {
                        let mut current = current.clone();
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
                validate_entry(path, &entry)?;
                if let Some(slot) = slot {
                    *slot = entry.clone();
                }
                observations.insert(
                    path.clone(),
                    Observation {
                        before: before.cloned(),
                        entry,
                    },
                );
            }
            Ok(())
        })();
        // Existing entries were replaced in place, releasing their old strings
        // promptly. Insert missing keys after the iterator releases its borrow,
        // including the successful prefix when a later entry failed. Append must
        // still see all local updates, including when its own write fails.
        for (path, observed) in &observations {
            if !local.entries.contains_key(path) {
                local.entries.insert(path.clone(), observed.entry.clone());
            }
        }
        prepared?;
        if self.record_may_exist || !observations.is_empty() {
            self.append_observations(observations)?;
        }
        Ok(())
    }
    fn append_observations(&mut self, observations: BTreeMap<String, Observation>) -> Result<()> {
        self.ensure_ready()?;
        let unchanged = self.record_may_exist && observations == self.journal.observations;
        let event = Event::Observe(observations);
        if !unchanged {
            return self.append(event);
        }
        validate_event(&self.journal, &event)?;
        // The retained map is already durable. Keep room for Finish, without
        // reserving a duplicate frame or advancing the on-disk sequence.
        let required = self
            .file_length
            .checked_add(Self::completion_room(&event)?)
            .ok_or_else(limit_error)?;
        #[cfg(test)]
        let limit = self.log_limit;
        #[cfg(not(test))]
        let limit = MAX_LOG_BYTES as u64;
        if required > limit {
            return Err(limit_error());
        }
        // Retain the existing identity/length checks and durability barrier.
        // Any failure seals this object just like a failed nonempty append.
        self.append_ready = false;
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
            &[],
        )?;
        self.append_ready = true;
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
        self.begin_mutation(
            root,
            path,
            physical,
            before,
            entry,
            Mutation::Record(publication),
        )
    }
    pub(crate) fn begin_delete_local(
        &mut self,
        root: &Dir,
        path: &str,
        before: Option<&ManifestEntry>,
        entry: &ManifestEntry,
    ) -> Result<()> {
        self.begin_mutation(root, path, path, before, entry, Mutation::DeleteLocal)
    }
    fn begin_mutation(
        &mut self,
        root: &Dir,
        path: &str,
        physical: &str,
        before: Option<&ManifestEntry>,
        entry: &ManifestEntry,
        mutation: Mutation,
    ) -> Result<()> {
        self.ensure_ready()?;
        if self.journal.pending.is_some() {
            return Err(Error::Centeral(
                "an earlier sync mutation still needs recovery".into(),
            ));
        }
        validate_entry(path, entry)?;
        validate_path(physical)?;
        let original = identity_at(root, physical)?;
        let publication = match mutation {
            Mutation::DeleteLocal if original.is_none() => {
                return Err(Error::Centeral(format!(
                    "local file changed during synchronization: {path}; retry to reconcile"
                )));
            }
            Mutation::DeleteLocal => None,
            Mutation::Record(publication) => publication.map(Identity::of),
        };
        self.append(Event::Begin(Box::new(Pending {
            path: path.into(),
            physical: physical.into(),
            effect: Effect {
                before: before.cloned(),
                applied: entry.clone(),
                preserved: Vec::new(),
            },
            original,
            publication,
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
    pub(super) fn resolve_delete_claim(
        &mut self,
        path: &str,
        outcome: storage::DeleteClaim,
    ) -> Result<storage::Claim> {
        let (claim, error) = match outcome {
            storage::DeleteClaim::Moved(claim) => return Ok(claim),
            storage::DeleteClaim::BeforeMoveFailure { claim, error } => (claim, error),
        };
        let directory = Identity::of(claim.dir.dir_metadata()?);
        let matches = self.journal.pending.as_ref().is_some_and(|pending| {
            pending.path == path
                && pending.physical == path
                && pending.original.is_some()
                && pending.effect.applied.deleted
                && pending.publication.is_none()
                && pending.backup.as_ref().is_some_and(|backup| {
                    backup.directory == directory && backup.location(path) == claim.location
                })
        });
        if !matches {
            return Err(invalid(
                "unmoved deletion claim does not match pending backup",
            ));
        }
        self.append(Event::DiscardPending)?;
        Err(error)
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
impl Backup {
    fn location(&self, physical: &str) -> String {
        let (parent, name) = physical.rsplit_once('/').unwrap_or(("", physical));
        if parent.is_empty() {
            format!("{}/{name}", self.name)
        } else {
            format!("{parent}/{}/{name}", self.name)
        }
    }
}

fn remember_backup(pending: &mut Pending) {
    if let Some(backup) = &pending.backup {
        let location = backup.location(&pending.physical);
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

    mod entry_validation {
        use super::*;

        // Frozen pre-R117 singleton validator. Do not call validate_entry here.
        fn old_singleton(path: &str, entry: &ManifestEntry) -> Result<()> {
            crate::validate_manifest(&Manifest {
                entries: BTreeMap::from([(path.into(), entry.clone())]),
            })
        }

        fn error(result: Result<()>) -> Option<String> {
            result.err().map(|error| format!("{error:?}"))
        }

        #[test]
        fn borrowed_entry_matches_singleton_metadata_and_path_precedence() {
            type Mutation = fn(&mut ManifestEntry);
            let current = entry(b"x", 10);
            let mut legacy = current.clone();
            legacy.object_key = None;
            legacy.size = crate::LEGACY_CHUNK_SIZE + 1;
            legacy.chunks = 2;
            let mut keyed_small = current.clone();
            keyed_small.size = 32_769;
            keyed_small.chunks = 2;
            let mut keyed_large = current.clone();
            keyed_large.object_key = Some(format!("{}-524288", current.content_hash));
            keyed_large.size = 524_289;
            keyed_large.chunks = 2;
            let mut limits = current.clone();
            limits.origin = "A".repeat(128);
            limits.modified_ms = i64::MAX as u64;
            let mut cases = vec![
                ("current", current.clone(), true),
                ("legacy", legacy, true),
                ("keyed 32KiB", keyed_small, true),
                ("keyed 512KiB", keyed_large, true),
                ("empty file", entry(b"", 10), true),
                ("deleted", tombstone(20), true),
                ("metadata limits", limits, true),
            ];
            let mutations: [(&str, Mutation); 13] = [
                ("empty origin", |e| e.origin.clear()),
                ("long origin", |e| e.origin = "a".repeat(129)),
                ("bad origin", |e| e.origin = "g".into()),
                ("large revision", |e| e.modified_ms = i64::MAX as u64 + 1),
                ("large size", |e| e.size = i64::MAX as u64 + 1),
                ("bad hash before bad key", |e| {
                    e.content_hash = "bad".into();
                    e.object_key = Some("bad".into());
                }),
                ("bad object key", |e| e.object_key = Some("bad".into())),
                ("unsupported chunk size", |e| {
                    e.object_key = Some(format!("{}-65536", e.content_hash));
                }),
                ("wrong chunk count", |e| e.chunks = 2),
                ("chunk count overflow", |e| {
                    e.size = 32_768 * i32::MAX as u64 + 1;
                }),
                ("deleted content", |e| e.deleted = true),
                ("deleted object key", |e| {
                    *e = tombstone(20);
                    e.object_key = Some("bad".into());
                }),
                ("metadata before deletion", |e| {
                    e.deleted = true;
                    e.origin.clear();
                }),
            ];
            for (name, mutate) in mutations {
                let mut value = current.clone();
                mutate(&mut value);
                cases.push((name, value, false));
            }
            let paths = [
                "a".to_owned(),
                "A/a/A/file".into(),
                "É/e\u{301}/é/file".into(),
                "İ/i\u{307}/file".into(),
                "ΟΣ/οσ/ος/file".into(),
                "A/\u{301}/file".into(),
                "\u{1100}/\u{1161}/file".into(),
                "x\u{ff0f}y/∕/⁄/file".into(),
                format!("{}/f", "é".repeat(2047)),
                "".into(),
                "/a".into(),
                "a/".into(),
                "a//b".into(),
                "a/../b".into(),
                "a\\b".into(),
                "a\0b".into(),
                "name.".into(),
                format!("{}/fx", "é".repeat(2047)),
            ];
            for (name, value, valid) in cases {
                assert_eq!(old_singleton("a", &value).is_ok(), valid, "{name}");
                for path in &paths {
                    let expected = old_singleton(path, &value);
                    let actual = validate_entry(path, &value);
                    if validate_path(path).is_err() {
                        assert!(
                            matches!(&expected, Err(Error::UnsafePath(found)) if found == path)
                        );
                    } else {
                        assert_eq!(expected.is_ok(), valid, "{name}: {path:?}");
                    }
                    assert_eq!(error(actual), error(expected), "{name}: {path:?}");
                }
            }
        }

        #[test]
        fn invalid_journal_entries_keep_error_order_and_recover_after_repair() {
            const APPLIED: &str = "a.txt";
            const OBSERVED: &str = "É/e\u{301}/observed";
            const PENDING: &str = "İ/i\u{307}/pending";
            let fixture = Fixture::new();
            storage::atomic_write(&fixture.root, "untouched.txt", b"keep").unwrap();
            let (parent, name) = storage::parent(&fixture.root, PENDING, true).unwrap();
            storage::atomic_write(&parent, &name, b"pending").unwrap();
            let original = identity_at(&fixture.root, PENDING).unwrap();
            assert!(original.is_some());
            let mut baseline = manifest(entry(b"old", 10));
            baseline
                .entries
                .insert(PENDING.into(), entry(b"pending", 10));
            let mut legacy = entry(b"observed", 11);
            legacy.object_key = None;
            let mut journal = Journal {
                version: 2,
                set_id: SET.into(),
                root: Identity::of(fixture.root.dir_metadata().unwrap()),
                baseline_hash: hash(&baseline).unwrap(),
                applied: BTreeMap::from([(
                    APPLIED.into(),
                    Effect {
                        before: baseline.entries.get(APPLIED).cloned(),
                        applied: tombstone(20),
                        preserved: Vec::new(),
                    },
                )]),
                observations: BTreeMap::from([(
                    OBSERVED.into(),
                    Observation {
                        before: Some(legacy.clone()),
                        entry: legacy,
                    },
                )]),
                pending: Some(Pending {
                    path: PENDING.into(),
                    physical: PENDING.into(),
                    effect: Effect {
                        before: baseline.entries.get(PENDING).cloned(),
                        applied: tombstone(20),
                        preserved: Vec::new(),
                    },
                    original,
                    publication: None,
                    backup: None,
                }),
                finishing: None,
            };
            validate_journal(&journal).unwrap();
            let slots: [fn(&mut Journal) -> &mut ManifestEntry; 6] = [
                |j| &mut j.applied.get_mut(APPLIED).unwrap().applied,
                |j| j.applied.get_mut(APPLIED).unwrap().before.as_mut().unwrap(),
                |j| &mut j.observations.get_mut(OBSERVED).unwrap().entry,
                |j| {
                    j.observations
                        .get_mut(OBSERVED)
                        .unwrap()
                        .before
                        .as_mut()
                        .unwrap()
                },
                |j| &mut j.pending.as_mut().unwrap().effect.applied,
                |j| j.pending.as_mut().unwrap().effect.before.as_mut().unwrap(),
            ];
            let originals = slots.map(|slot| slot(&mut journal).clone());
            slots[0](&mut journal).size = 1;
            slots[1](&mut journal).origin.clear();
            slots[2](&mut journal).content_hash = "bad".into();
            slots[3](&mut journal).object_key = Some("bad".into());
            slots[4](&mut journal).origin.clear();
            slots[5](&mut journal).chunks = 2;
            let paths = [APPLIED, APPLIED, OBSERVED, OBSERVED, PENDING, PENDING];
            for index in 0..slots.len() {
                let expected = error(old_singleton(paths[index], slots[index](&mut journal)));
                assert!(expected.is_some());
                assert_eq!(error(validate_journal(&journal)), expected);
                // Valid framing/checksums: the failure must be entry validation.
                let mut bytes = MAGIC.to_vec();
                bytes.extend(frame(0, &serde_json::to_vec(&journal).unwrap()).unwrap());
                replace_journal(&fixture, &bytes);
                assert_eq!(
                    error(
                        Progress::open(&fixture.state, SET, &fixture.root, &baseline).map(|_| ())
                    ),
                    expected
                );
                assert_eq!(journal_bytes(&fixture), bytes);
                assert_eq!(fixture.root.read("untouched.txt").unwrap(), b"keep");
                *slots[index](&mut journal) = originals[index].clone();
            }
            let mut bytes = MAGIC.to_vec();
            bytes.extend(frame(0, &serde_json::to_vec(&journal).unwrap()).unwrap());
            replace_journal(&fixture, &bytes);
            let mut reopened = fixture.open(&baseline);
            assert_eq!(
                serde_json::to_value(&reopened.journal).unwrap(),
                serde_json::to_value(&journal).unwrap()
            );
            // Nothing was moved or published; reopening can discard this Begin.
            reopened.recover(&fixture.root).unwrap();
            assert!(reopened.journal.pending.is_none());
            let committed = reopened.overlay(&baseline).into_owned();
            reopened.finish(&committed).unwrap();
            let finished_bytes = journal_bytes(&fixture);
            drop(reopened);

            // Even a matching Finish must not hide an invalid retained entry.
            let mut finished = decode_log(&finished_bytes).unwrap();
            let invalid = &mut finished.applied.get_mut(APPLIED).unwrap().applied;
            invalid.origin.clear();
            let expected = error(old_singleton(APPLIED, invalid));
            let mut corrupt = MAGIC.to_vec();
            corrupt.extend(frame(0, &serde_json::to_vec(&finished).unwrap()).unwrap());
            replace_journal(&fixture, &corrupt);
            assert_eq!(
                error(Progress::open(&fixture.state, SET, &fixture.root, &committed).map(|_| ())),
                expected
            );
            assert_eq!(journal_bytes(&fixture), corrupt);
            replace_journal(&fixture, &finished_bytes);
            let reopened = fixture.open(&committed);
            assert!(reopened.journal.applied.is_empty());
            assert!(reopened.journal.observations.is_empty());
            assert!(reopened.journal.pending.is_none());
            assert!(!reopened.record_may_exist);
            assert!(
                storage::read_optional(&fixture.state, &format!("applied-{SET}.json"))
                    .unwrap()
                    .is_none()
            );
            assert_eq!(fixture.root.read("untouched.txt").unwrap(), b"keep");
            assert_eq!(
                storage::read_optional(&fixture.root, PENDING)
                    .unwrap()
                    .unwrap(),
                b"pending"
            );
        }
    }

    mod observation_borrowing {
        use super::*;
        use crate::{
            Action, SyncMode, adopt_first_remote_metadata, first_observation_paths, plan_manifests,
            preserve_unchanged_metadata,
        };

        type Plan = (Manifest, Vec<Action>, usize);
        type Prepare =
            for<'a> fn(&mut Progress, &'a Manifest, Manifest, &Manifest, SyncMode) -> Prepared<'a>;

        struct Prepared<'a> {
            base: Cow<'a, Manifest>,
            local: Manifest,
            plan: Result<Plan>,
        }

        // Frozen pre-R80 caller preparation and overlay, starting with an already
        // scanned/reconciled manifest. Observation and planning deliberately use
        // the same current implementation for both selectors.
        fn legacy_prepare<'a>(
            progress: &mut Progress,
            saved: &'a Manifest,
            raw: Manifest,
            remote: &Manifest,
            mode: SyncMode,
        ) -> Prepared<'a> {
            let mut base = saved.clone();
            for (path, effect) in &progress.journal.applied {
                base.entries.insert(path.clone(), effect.applied.clone());
            }
            let mut local = raw.clone();
            let plan = (|| {
                preserve_unchanged_metadata(&mut local, &base)?;
                let first = first_observation_paths(&base, &local, progress);
                progress.observe(&mut local, &raw, &base, "b", 40)?;
                finish_plan(&base, &mut local, remote, &first, mode)
            })();
            Prepared {
                base: Cow::Owned(base),
                local,
                plan,
            }
        }

        fn borrowed_prepare<'a>(
            progress: &mut Progress,
            saved: &'a Manifest,
            raw: Manifest,
            remote: &Manifest,
            mode: SyncMode,
        ) -> Prepared<'a> {
            prepare_with_observer(progress, saved, raw, remote, mode, Progress::observe)
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        fn pre_r81_prepare<'a>(
            progress: &mut Progress,
            saved: &'a Manifest,
            raw: Manifest,
            remote: &Manifest,
            mode: SyncMode,
        ) -> Prepared<'a> {
            prepare_with_observer(progress, saved, raw, remote, mode, pre_r81_observe)
        }

        fn prepare_with_observer<'a>(
            progress: &mut Progress,
            saved: &'a Manifest,
            raw: Manifest,
            remote: &Manifest,
            mode: SyncMode,
            observe: Observer,
        ) -> Prepared<'a> {
            let base = progress.overlay(saved);
            let retained_raw = progress.raw_observations(&raw, &base);
            let mut local = raw;
            let plan = (|| {
                preserve_unchanged_metadata(&mut local, &base)?;
                let first = first_observation_paths(&base, &local, progress);
                observe(progress, &mut local, &retained_raw, &base, "b", 40)?;
                drop(retained_raw);
                finish_plan(&base, &mut local, remote, &first, mode)
            })();
            Prepared { base, local, plan }
        }

        fn finish_plan(
            base: &Manifest,
            local: &mut Manifest,
            remote: &Manifest,
            first: &BTreeSet<String>,
            mode: SyncMode,
        ) -> Result<Plan> {
            let checks = adopt_first_remote_metadata(local, remote, first);
            let (merged, mut actions, conflicts) =
                plan_manifests(mode, base, local, remote, "b", 40)?;
            actions.extend(checks);
            actions.sort_by_key(|action| {
                !matches!(action, Action::DeleteLocal(_) | Action::DeleteRemote(_))
            });
            Ok((merged, actions, conflicts))
        }

        #[test]
        fn preparation_borrows_only_empty_overlay_and_snapshots_retained_raw_entries() {
            let fixture = Fixture::new();
            let base = Manifest {
                entries: ["kept", "missing", "stale"]
                    .into_iter()
                    .map(|path| (path.into(), entry(b"original", 10)))
                    .collect(),
            };
            let mut progress = fixture.open(&base);
            let raw = Manifest {
                entries: ["kept", "stale", "new", "unobserved"]
                    .into_iter()
                    .map(|path| (path.into(), entry(b"scan", 90)))
                    .collect(),
            };
            assert!(progress.raw_observations(&raw, &base).entries.is_empty());
            let borrowed = progress.overlay(&base);
            assert!(matches!(borrowed, Cow::Borrowed(_)));
            assert!(std::ptr::eq(borrowed.as_ref(), &base));
            // The returned borrow must not retain an immutable borrow of Progress.
            progress
                .append(Event::Observe(
                    ["kept", "missing", "stale", "new"]
                        .into_iter()
                        .map(|path| {
                            (
                                path.into(),
                                Observation {
                                    before: if path == "stale" {
                                        Some(entry(b"older", 9))
                                    } else {
                                        base.entries.get(path).cloned()
                                    },
                                    entry: entry(b"observed", 20),
                                },
                            )
                        })
                        .collect(),
                ))
                .unwrap();
            assert_eq!(*borrowed, base);
            let snapshot = progress.raw_observations(&raw, &base);
            assert_eq!(
                snapshot
                    .entries
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["kept", "new"]
            );
            for (path, value) in &snapshot.entries {
                assert_eq!(Some(value), raw.entries.get(path));
            }
            progress.journal.applied.insert(
                "kept".into(),
                Effect {
                    before: base.entries.get("kept").cloned(),
                    applied: tombstone(30),
                    preserved: Vec::new(),
                },
            );
            let owned = progress.overlay(&base);
            assert!(matches!(owned, Cow::Owned(_)));
            assert_eq!(owned.entries["kept"], tombstone(30));
            assert_eq!(base.entries["kept"], entry(b"original", 10));
            // The overlay is a snapshot, not a live view into later journal effects.
            progress.journal.applied.clear();
            assert_eq!(owned.entries["kept"], tombstone(30));
        }

        #[test]
        fn preparation_keeps_idle_record_behavior_and_owned_plan() {
            let fixture = Fixture::new();
            for base in [Manifest::default(), manifest(entry(b"unchanged", 10))] {
                for existing in [false, true] {
                    let mut expected = None;
                    for prepare in [legacy_prepare as Prepare, borrowed_prepare] {
                        let empty = BTreeMap::new();
                        let mut progress =
                            reset_progress(&fixture, &base, existing.then_some(&empty));
                        let mut raw = base.clone();
                        for value in raw.entries.values_mut() {
                            value.modified_ms = 99;
                        }
                        let writes = storage::durability_writes::Recorder::start();
                        let prepared =
                            prepare(&mut progress, &base, raw, &base, SyncMode::SendReceive);
                        let written = writes.bytes();
                        drop(writes);
                        assert_eq!(*prepared.base, base);
                        assert_eq!(prepared.local, base);
                        let (mut merged, actions, conflicts) = prepared.plan.unwrap();
                        assert_eq!(merged, base);
                        assert!(actions.is_empty());
                        assert_eq!(conflicts, 0);
                        merged.entries.insert("new.txt".into(), tombstone(40));
                        assert!(!base.entries.contains_key("new.txt"));
                        assert_eq!(*prepared.base, base);
                        assert_eq!(
                            written, 0,
                            "equal empty maps preserve existing records without an event"
                        );
                        let actual = outcome(&fixture, &progress, prepared.local, Ok(()), written);
                        assert_eq!(actual.bytes.is_some(), existing);
                        if let Some(expected) = &expected {
                            assert_eq!(&actual, expected);
                        } else {
                            expected = Some(actual);
                        }
                    }
                }
            }
        }

        #[test]
        fn preparation_matches_legacy_retry_selection_plans_and_journal_bytes() {
            let fixture = Fixture::new();
            let original = entry(b"original", 10);
            let observed = entry(b"observed", 20);
            let base = Manifest {
                entries: [
                    "same",
                    "retained",
                    "reverted",
                    "recreated",
                    "stale",
                    "missing",
                    "already-deleted",
                    "base-deletion",
                    "applied-live",
                    "applied-deleted",
                ]
                .into_iter()
                .map(|path| (path.into(), original.clone()))
                .chain([("base-tombstone".into(), tombstone(10))])
                .collect(),
            };
            let raw = Manifest {
                entries: BTreeMap::from([
                    ("same".into(), entry(b"original", 99)),
                    ("retained".into(), entry(b"observed", 99)),
                    ("reverted".into(), entry(b"original", 9)),
                    ("recreated".into(), entry(b"original", 9)),
                    ("stale".into(), entry(b"changed", 5)),
                    ("orphan".into(), entry(b"observed", 99)),
                    ("new".into(), entry(b"new", 5)),
                    ("applied-live".into(), entry(b"applied", 99)),
                ]),
            };
            let previous = [
                "retained",
                "reverted",
                "recreated",
                "stale",
                "missing",
                "already-deleted",
                "orphan",
            ]
            .into_iter()
            .map(|path| {
                (
                    path.into(),
                    Observation {
                        before: if path == "stale" {
                            Some(entry(b"older", 9))
                        } else {
                            base.entries.get(path).cloned()
                        },
                        entry: if matches!(path, "recreated" | "already-deleted") {
                            tombstone(20)
                        } else {
                            observed.clone()
                        },
                    },
                )
            })
            .collect();
            let mut remote = base.clone();
            remote.entries.insert("new".into(), entry(b"new", 80));
            for effects in [false, true] {
                for mode in [
                    SyncMode::SendReceive,
                    SyncMode::SendOnly,
                    SyncMode::ReceiveOnly,
                ] {
                    let mut expected = None;
                    for prepare in [legacy_prepare as Prepare, borrowed_prepare] {
                        let mut progress = reset_progress(&fixture, &base, Some(&previous));
                        if effects {
                            for (path, applied) in [
                                ("applied-live", entry(b"applied", 30)),
                                ("applied-deleted", tombstone(30)),
                            ] {
                                progress.journal.applied.insert(
                                    path.into(),
                                    Effect {
                                        before: base.entries.get(path).cloned(),
                                        applied,
                                        preserved: Vec::new(),
                                    },
                                );
                            }
                            storage::atomic_write(
                                &fixture.state,
                                &progress.name,
                                &checkpoint(&progress.journal).unwrap(),
                            )
                            .unwrap();
                            drop(progress);
                            progress = fixture.open(&base);
                        }
                        let writes = storage::durability_writes::Recorder::start();
                        let prepared = prepare(&mut progress, &base, raw.clone(), &remote, mode);
                        let written = writes.bytes();
                        drop(writes);
                        assert_eq!(prepared.local.entries["same"], original);
                        assert_eq!(prepared.local.entries["retained"], observed);
                        for path in ["reverted", "recreated"] {
                            let mut recreated = original.clone();
                            recreated.modified_ms = 21;
                            assert_eq!(prepared.local.entries[path], recreated);
                        }
                        assert_eq!(prepared.local.entries["missing"], tombstone(40));
                        assert_eq!(prepared.local.entries["already-deleted"], tombstone(20));
                        assert_eq!(prepared.local.entries["new"], remote.entries["new"]);
                        if mode == SyncMode::SendReceive {
                            assert!(prepared.plan.is_ok());
                        }
                        let plan = prepared
                            .plan
                            .as_ref()
                            .cloned()
                            .map_err(|e| format!("{e:?}"));
                        let actual = (
                            prepared.base.into_owned(),
                            plan,
                            outcome(
                                &fixture,
                                &progress,
                                prepared.local,
                                prepared.plan.map(|_| ()),
                                written,
                            ),
                        );
                        assert_eq!(
                            serde_json::to_value(
                                decode_log(actual.2.bytes.as_ref().unwrap()).unwrap()
                            )
                            .unwrap(),
                            actual.2.journal
                        );
                        if let Some(expected) = &expected {
                            assert_eq!(&actual, expected);
                        } else {
                            expected = Some(actual);
                        }
                    }
                }
            }
        }

        #[test]
        fn preparation_matches_legacy_failure_prefix_and_append_sealing() {
            let fixture = Fixture::new();
            for failure in ["normalization", "observation", "log-limit", "write"] {
                let mut base = Manifest {
                    entries: ["a", "z", "zz"]
                        .into_iter()
                        .map(|path| (path.into(), entry(b"original", 10)))
                        .collect(),
                };
                if failure == "normalization" {
                    base.entries.get_mut("z").unwrap().modified_ms = i64::MAX as u64;
                }
                let previous = base
                    .entries
                    .iter()
                    .map(|(path, value)| {
                        let mut observed = entry(b"observed", 20);
                        if failure == "observation" && path == "z" {
                            observed.modified_ms = i64::MAX as u64;
                        }
                        (
                            path.clone(),
                            Observation {
                                before: Some(value.clone()),
                                entry: observed,
                            },
                        )
                    })
                    .collect();
                let raw = Manifest {
                    entries: BTreeMap::from([
                        ("a".into(), entry(b"observed", 99)),
                        ("z".into(), entry(b"changed", 5)),
                        ("zz".into(), entry(b"later", 30)),
                    ]),
                };
                let mut expected = None;
                for prepare in [legacy_prepare as Prepare, borrowed_prepare] {
                    let mut progress = reset_progress(&fixture, &base, Some(&previous));
                    let prefix = journal_bytes(&fixture);
                    let prior = serde_json::to_value(&progress.journal).unwrap();
                    if failure == "log-limit" {
                        progress.log_limit = progress.file_length;
                    }
                    let fault = (failure == "write").then(|| {
                        storage::append_write_fault::Failure::start(
                            &fixture.state,
                            &progress.name,
                            FRAME_HEADER + 71,
                        )
                        .unwrap()
                    });
                    let writes = storage::durability_writes::Recorder::start();
                    let prepared = prepare(
                        &mut progress,
                        &base,
                        raw.clone(),
                        &base,
                        SyncMode::SendReceive,
                    );
                    let written = writes.bytes();
                    drop(writes);
                    assert!(prepared.plan.is_err(), "{failure}");
                    let (first_revision, stopped_revision) = match failure {
                        "normalization" => {
                            assert!(matches!(&prepared.plan, Err(Error::Centeral(message))
                                if message == "timestamp cannot advance for z"));
                            (99, 5)
                        }
                        "observation" => {
                            assert!(matches!(&prepared.plan, Err(Error::Centeral(message))
                                if message == "sync revision cannot advance"));
                            (20, 11)
                        }
                        _ => (20, 21),
                    };
                    assert_eq!(
                        prepared.local.entries["a"],
                        entry(b"observed", first_revision)
                    );
                    assert_eq!(
                        prepared.local.entries["z"],
                        entry(b"changed", stopped_revision)
                    );
                    assert_eq!(prepared.local.entries["zz"], entry(b"later", 30));
                    assert_eq!(serde_json::to_value(&progress.journal).unwrap(), prior);
                    assert_eq!(progress.append_ready, failure != "write");
                    if let Some(fault) = &fault {
                        assert!(matches!(&prepared.plan, Err(Error::Io(_))));
                        assert_eq!(fault.counts().1, 1);
                        assert_eq!(written, (FRAME_HEADER + 71) as u64);
                        assert_eq!(&journal_bytes(&fixture)[..prefix.len()], prefix);
                        assert!(progress.finish(&base).is_err());
                        assert_eq!(fault.counts().1, 1);
                    } else {
                        assert_eq!(written, 0);
                        assert_eq!(journal_bytes(&fixture), prefix);
                    }
                    drop(fault);
                    let error = format!("{:?}", prepared.plan.as_ref().unwrap_err());
                    let actual = (
                        prepared.base.into_owned(),
                        error,
                        outcome(
                            &fixture,
                            &progress,
                            prepared.local,
                            prepared.plan.map(|_| ()),
                            written,
                        ),
                    );
                    drop(progress);
                    let reopened = fixture.open(&base);
                    assert_eq!(serde_json::to_value(&reopened.journal).unwrap(), prior);
                    if let Some(expected) = &expected {
                        assert_eq!(&actual, expected, "{failure}");
                    } else {
                        expected = Some(actual);
                    }
                }
            }
        }

        #[test]
        fn equal_observations_keep_durable_prefix_reopen_effects_and_finish() {
            let fixture = Fixture::new();
            let base = manifest(entry(b"original", 10));
            for has_observation in [false, true] {
                let previous = if has_observation {
                    BTreeMap::from([(
                        "a.txt".into(),
                        Observation {
                            before: base.entries.get("a.txt").cloned(),
                            entry: entry(b"observed", 20),
                        },
                    )])
                } else {
                    BTreeMap::new()
                };
                let mut progress = reset_progress(&fixture, &base, Some(&previous));
                progress
                    .begin(
                        &fixture.root,
                        "removed.txt",
                        "removed.txt",
                        None,
                        &tombstone(30),
                        None,
                    )
                    .unwrap();
                progress.commit().unwrap();
                let effective = progress.overlay(&base).into_owned();
                let raw = manifest(entry(
                    if has_observation {
                        b"observed"
                    } else {
                        b"original"
                    },
                    99,
                ));
                let expected = manifest(entry(
                    if has_observation {
                        b"observed"
                    } else {
                        b"original"
                    },
                    if has_observation { 20 } else { 10 },
                ));
                for after_finish in [false, true] {
                    if after_finish {
                        progress.finish(&effective).unwrap();
                    }
                    let prefix = journal_bytes(&fixture);
                    let state = serde_json::to_value(&progress.journal).unwrap();
                    let sequence = progress.next_sequence;
                    let mut local = raw.clone();
                    preserve_unchanged_metadata(&mut local, &effective).unwrap();
                    let writes = storage::durability_writes::Recorder::start();
                    progress
                        .observe(&mut local, &raw, &effective, "b", 40)
                        .unwrap();
                    assert_eq!(writes.bytes(), 0);
                    drop(writes);
                    assert_eq!(local, expected);
                    assert_eq!(progress.next_sequence, sequence);
                    assert_eq!(progress.file_length, prefix.len() as u64);
                    assert_eq!(journal_bytes(&fixture), prefix);
                    assert_eq!(serde_json::to_value(&progress.journal).unwrap(), state);
                    assert!(progress.append_ready && progress.record_may_exist);
                    drop(progress);
                    progress = fixture.open(&base);
                    assert_eq!(serde_json::to_value(&progress.journal).unwrap(), state);
                    assert_eq!(*progress.overlay(&base), effective);
                }
                // The equal Observe must not erase the Finish or prematurely
                // retire a journal whose final baseline has not been published.
                storage::atomic_write(
                    &fixture.state,
                    &format!("{SET}.json"),
                    &serde_json::to_vec(&effective).unwrap(),
                )
                .unwrap();
                drop(progress);
                let retired = fixture.open(&effective);
                assert!(!retired.record_may_exist);
                assert!(
                    storage::read_optional(&fixture.state, &retired.name)
                        .unwrap()
                        .is_none()
                );
            }
        }

        #[test]
        fn observation_dedup_compares_full_predecessor_entry_and_keys() {
            let fixture = Fixture::new();
            let base = manifest(entry(b"old", 10));
            let previous = BTreeMap::from([(
                "a.txt".into(),
                Observation {
                    before: base.entries.get("a.txt").cloned(),
                    entry: entry(b"new", 20),
                },
            )]);
            for field in [
                "before",
                "before-none",
                "revision",
                "origin",
                "content",
                "size",
                "object-key",
                "deleted",
                "key",
            ] {
                let mut progress = reset_progress(&fixture, &base, Some(&previous));
                let prefix = journal_bytes(&fixture);
                let sequence = progress.next_sequence;
                progress.append_observations(previous.clone()).unwrap();
                assert_eq!(progress.next_sequence, sequence);
                assert_eq!(journal_bytes(&fixture), prefix);
                let mut changed = previous.clone();
                let value = changed.get_mut("a.txt").unwrap();
                match field {
                    "before" => value.before.as_mut().unwrap().modified_ms = 11,
                    "before-none" => value.before = None,
                    "revision" => value.entry.modified_ms = 21,
                    "origin" => value.entry.origin = "c".into(),
                    "content" => value.entry = entry(b"NEW", 20),
                    "size" => value.entry.size += 1,
                    "object-key" => value.entry.object_key = None,
                    "deleted" => value.entry = tombstone(20),
                    "key" => {
                        let value = changed.remove("a.txt").unwrap();
                        changed.insert("b.txt".into(), value);
                    }
                    _ => unreachable!(),
                }
                let suffix = frame(
                    sequence,
                    &serde_json::to_vec(&Event::Observe(changed.clone())).unwrap(),
                )
                .unwrap();
                let writes = storage::durability_writes::Recorder::start();
                progress.append_observations(changed.clone()).unwrap();
                assert_eq!(writes.bytes(), suffix.len() as u64, "{field}");
                drop(writes);
                assert_eq!(progress.next_sequence, sequence + 1);
                let bytes = journal_bytes(&fixture);
                assert_eq!(&bytes[..prefix.len()], prefix);
                assert_eq!(&bytes[prefix.len()..], suffix);
                drop(progress);
                assert_eq!(fixture.open(&base).journal.observations, changed, "{field}");
            }
        }

        #[test]
        fn observation_dedup_still_persists_removed_rows_and_empty_replacement() {
            let fixture = Fixture::new();
            let base = Manifest {
                entries: ["a", "z"]
                    .into_iter()
                    .map(|path| (path.into(), entry(b"original", 10)))
                    .collect(),
            };
            for removed in [1, 2] {
                let previous: BTreeMap<_, _> = base
                    .entries
                    .iter()
                    .enumerate()
                    .map(|(index, (path, value))| {
                        (
                            path.clone(),
                            Observation {
                                before: Some(if index < removed {
                                    entry(b"old", 9)
                                } else {
                                    value.clone()
                                }),
                                entry: entry(b"observed", 20),
                            },
                        )
                    })
                    .collect();
                let raw = Manifest {
                    entries: base
                        .entries
                        .iter()
                        .enumerate()
                        .map(|(index, (path, value))| {
                            (
                                path.clone(),
                                if index < removed {
                                    value.clone()
                                } else {
                                    entry(b"observed", 99)
                                },
                            )
                        })
                        .collect(),
                };
                let mut expected = None;
                for observe in [pre_r81_observe as Observer, Progress::observe] {
                    let mut progress = reset_progress(&fixture, &base, Some(&previous));
                    let mut local = raw.clone();
                    preserve_unchanged_metadata(&mut local, &base).unwrap();
                    let writes = storage::durability_writes::Recorder::start();
                    let result = observe(&mut progress, &mut local, &raw, &base, "b", 40);
                    let written = writes.bytes();
                    drop(writes);
                    assert!(result.is_ok());
                    assert!(written > 0, "clearing rows is a durable change");
                    assert_eq!(progress.journal.observations.len(), 2 - removed);
                    let actual = outcome(&fixture, &progress, local, result, written);
                    drop(progress);
                    assert_eq!(
                        serde_json::to_value(&fixture.open(&base).journal).unwrap(),
                        actual.journal
                    );
                    if let Some(expected) = &expected {
                        assert_eq!(&actual, expected);
                    } else {
                        expected = Some(actual);
                    }
                }
            }
        }

        #[test]
        fn equal_observations_reject_pending_and_failed_append_before_retry() {
            let fixture = Fixture::new();
            let base = Manifest::default();
            let previous = BTreeMap::from([(
                "a.txt".into(),
                Observation {
                    before: None,
                    entry: entry(b"observed", 20),
                },
            )]);
            let raw = manifest(entry(b"observed", 99));
            let mut progress = reset_progress(&fixture, &base, Some(&previous));
            progress
                .begin(
                    &fixture.root,
                    "pending.txt",
                    "pending.txt",
                    None,
                    &tombstone(30),
                    None,
                )
                .unwrap();
            let prefix = journal_bytes(&fixture);
            let mut local = raw.clone();
            let error = progress
                .observe(&mut local, &raw, &base, "b", 40)
                .unwrap_err();
            assert!(
                matches!(error, Error::Centeral(message) if message.contains("observation while pending"))
            );
            assert_eq!(local, manifest(entry(b"observed", 20)));
            assert!(progress.append_ready);
            assert_eq!(journal_bytes(&fixture), prefix);
            drop(progress);

            let mut progress = reset_progress(&fixture, &base, Some(&previous));
            let fault = storage::append_write_fault::Failure::start(
                &fixture.state,
                &progress.name,
                FRAME_HEADER + 71,
            )
            .unwrap();
            let mut changed = previous.clone();
            changed.get_mut("a.txt").unwrap().entry.modified_ms = 21;
            assert!(matches!(
                progress.append_observations(changed),
                Err(Error::Io(_))
            ));
            assert!(!progress.append_ready);
            assert_eq!(progress.journal.observations, previous);
            let partial = journal_bytes(&fixture);
            let mut local = raw.clone();
            assert!(
                progress
                    .observe(&mut local, &raw, &base, "b", 40)
                    .unwrap_err()
                    .to_string()
                    .contains("reopen")
            );
            assert_eq!(local, raw, "ensure_ready precedes local updates");
            assert_eq!(fault.counts().1, 1);
            assert_eq!(journal_bytes(&fixture), partial);
            drop(fault);
            drop(progress);
            assert_eq!(fixture.open(&base).journal.observations, previous);
        }

        #[test]
        fn equal_observations_keep_existing_file_checks_and_seal_failures() {
            let fixture = Fixture::new();
            let base = Manifest::default();
            let previous = BTreeMap::from([(
                "a.txt".into(),
                Observation {
                    before: None,
                    entry: entry(b"observed", 20),
                },
            )]);
            let raw = manifest(entry(b"observed", 99));
            for change in ["missing", "truncated", "replaced"] {
                let mut progress = reset_progress(&fixture, &base, Some(&previous));
                let prefix = journal_bytes(&fixture);
                match change {
                    "missing" => storage::remove(&fixture.state, &progress.name).unwrap(),
                    "truncated" => fixture
                        .state
                        .open_with(&progress.name, cap_std::fs::OpenOptions::new().write(true))
                        .unwrap()
                        .set_len(prefix.len() as u64 - 1)
                        .unwrap(),
                    "replaced" => replace_journal(&fixture, &prefix),
                    _ => unreachable!(),
                }
                let expected = storage::read_optional(&fixture.state, &progress.name).unwrap();
                let mut local = raw.clone();
                let writes = storage::durability_writes::Recorder::start();
                let result = progress.observe(&mut local, &raw, &base, "b", 40);
                assert_eq!(writes.bytes(), 0);
                drop(writes);
                if change == "missing" {
                    assert!(
                        matches!(result, Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound)
                    );
                } else {
                    assert!(
                        matches!(result, Err(Error::Centeral(message)) if message.contains("identity or length changed"))
                    );
                }
                assert!(!progress.append_ready);
                assert_eq!(progress.journal.observations, previous);
                assert!(progress.finish(&base).is_err());
                assert_eq!(
                    storage::read_optional(&fixture.state, &progress.name).unwrap(),
                    expected
                );
            }
        }

        #[test]
        fn equal_observations_reserve_finish_without_reserving_duplicate_frame() {
            let fixture = Fixture::new();
            let base = Manifest::default();
            let previous = BTreeMap::from([(
                "a.txt".into(),
                Observation {
                    before: None,
                    entry: entry(b"observed", 20),
                },
            )]);
            let mut progress = reset_progress(&fixture, &base, Some(&previous));
            let prefix = journal_bytes(&fixture);
            let sequence = progress.next_sequence;
            let reserve = Progress::completion_room(&Event::Observe(previous.clone())).unwrap();
            progress.log_limit = progress.file_length + reserve - 1;
            assert!(progress.append_observations(previous.clone()).is_err());
            assert!(progress.append_ready);
            assert_eq!(journal_bytes(&fixture), prefix);
            progress.log_limit += 1;
            let writes = storage::durability_writes::Recorder::start();
            progress.append_observations(previous.clone()).unwrap();
            assert_eq!(writes.bytes(), 0);
            drop(writes);
            assert_eq!(progress.next_sequence, sequence);
            assert_eq!(journal_bytes(&fixture), prefix);
            let mut changed = previous.clone();
            changed.get_mut("a.txt").unwrap().entry.modified_ms = 21;
            assert!(progress.append_observations(changed).is_err());
            assert!(progress.append_ready);
            assert_eq!(progress.journal.observations, previous);
            progress.finish(&manifest(entry(b"observed", 20))).unwrap();
            assert_eq!(progress.file_length, progress.log_limit);
            assert_eq!(progress.next_sequence, sequence + 1);
            assert!(progress.append_observations(previous.clone()).is_err());
            assert!(progress.append_ready);
            assert_eq!(
                decode_log(&journal_bytes(&fixture)).unwrap().observations,
                previous
            );
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        #[test]
        #[ignore = "one R80_PREPARATION=legacy|candidate selection per fresh release process"]
        fn manifest_preparation_workload() {
            let selection = std::env::var("R80_PREPARATION").expect("legacy|candidate");
            let prepare: Prepare = match selection.as_str() {
                "legacy" => legacy_prepare,
                "candidate" => borrowed_prepare,
                _ => panic!("R80_PREPARATION must be legacy or candidate"),
            };
            let count: usize = std::env::var("R80_ENTRIES")
                .unwrap_or_else(|_| "32000".into())
                .parse()
                .unwrap();
            assert!(count > 0);
            let case = std::env::var("R80_RETRY").unwrap_or_else(|_| "empty".into());
            // Both R80 preparation selectors now share deduplicating observation.
            run_preparation_workload(&selection, prepare, count, &case, false, true);
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        #[test]
        #[ignore = "one R81_OBSERVER=legacy|candidate selection per fresh release process"]
        fn observation_dedup_workload() {
            let selection = std::env::var("R81_OBSERVER").expect("legacy|candidate");
            let prepare: Prepare = match selection.as_str() {
                "legacy" => pre_r81_prepare,
                "candidate" => borrowed_prepare,
                _ => panic!("R81_OBSERVER must be legacy or candidate"),
            };
            let count = std::env::var("R81_ENTRIES")
                .unwrap_or_else(|_| "32000".into())
                .parse()
                .unwrap();
            let case = std::env::var("R81_RETRY").unwrap_or_else(|_| "dense".into());
            let changed = match std::env::var("R81_CHANGE")
                .unwrap_or_else(|_| "stable".into())
                .as_str()
            {
                "stable" => false,
                "changed" => true,
                _ => panic!("R81_CHANGE must be stable or changed"),
            };
            run_preparation_workload(
                &selection,
                prepare,
                count,
                &case,
                changed,
                selection == "candidate",
            );
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        fn run_preparation_workload(
            selection: &str,
            prepare: Prepare,
            count: usize,
            case: &str,
            changed: bool,
            deduplicates: bool,
        ) {
            assert!(count > 0);
            assert!(matches!(case, "empty" | "sparse" | "dense"));
            assert!(!changed || case != "empty");
            let retained =
                |index: usize| case == "dense" || (case == "sparse" && index.is_multiple_of(64));
            let path_for = |index| format!("documents/item-{index:012}.txt");
            let base = Manifest {
                entries: (0..count)
                    .map(|index| {
                        let path = path_for(index);
                        let value = entry(path.as_bytes(), 10);
                        (path, value)
                    })
                    .collect(),
            };
            let mut raw = Manifest {
                entries: base
                    .entries
                    .iter()
                    .map(|(path, value)| {
                        let mut scan = value.clone();
                        scan.modified_ms = 99;
                        scan.origin = "beef".into();
                        scan.object_key = None;
                        (path.clone(), scan)
                    })
                    .collect(),
            };
            let mut remote = base.clone();
            for (index, value) in remote.entries.values_mut().enumerate() {
                if retained(index) {
                    value.modified_ms = 20;
                }
            }
            // Change the last retained row so the non-equal control also pays
            // for comparing the otherwise identical observation prefix.
            let changed_path = changed.then(|| {
                path_for(if case == "sparse" {
                    (count - 1) / 64 * 64
                } else {
                    count - 1
                })
            });
            if let Some(path) = &changed_path {
                let mut value = entry(format!("changed:{path}").as_bytes(), 30);
                value.origin = "beef".into();
                value.object_key = None;
                raw.entries.insert(path.clone(), value.clone());
                remote.entries.insert(path.clone(), value);
            }
            crate::validate_manifest(&raw).unwrap();
            let fixture = Fixture::new();
            let mut progress = fixture.open(&base);
            let observations = || {
                base.entries
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| retained(*index))
                    .map(|(_, (path, value))| {
                        (
                            path.clone(),
                            Observation {
                                before: Some(value.clone()),
                                entry: {
                                    let mut observed = value.clone();
                                    observed.modified_ms = 20;
                                    observed
                                },
                            },
                        )
                    })
                    .collect::<BTreeMap<_, _>>()
            };
            let retry_count = (0..count).filter(|index| retained(*index)).count();
            if retry_count != 0 {
                progress.append(Event::Observe(observations())).unwrap();
            }
            let initial_length = progress.file_length;
            let sequence = progress.next_sequence;
            let cpu_ticks = || {
                let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
                let fields: Vec<_> = stat
                    .rsplit_once(") ")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .collect();
                fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
            };
            let writes = storage::durability_writes::Recorder::start();
            let setup_status = std::fs::read_to_string("/proc/self/status").unwrap();
            let setup_hwm_kib = setup_status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let before_cpu = cpu_ticks();
            let started = std::time::Instant::now();
            let prepared = prepare(&mut progress, &base, raw, &remote, SyncMode::SendReceive);
            let elapsed = started.elapsed();
            let cpu = cpu_ticks() - before_cpu;
            let written = writes.bytes();
            drop(writes);
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let hwm = status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap();
            let rss_kib = status
                .lines()
                .find(|line| line.starts_with("VmRSS:"))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();

            // No other selector is run. All output/byte verification follows the
            // measurement; setup and progress opening precede it for both paths.
            assert_eq!(*prepared.base, base);
            assert_eq!(prepared.local, remote);
            let (merged, actions, conflicts) = prepared.plan.unwrap();
            assert_eq!(merged, remote);
            assert!(actions.is_empty());
            assert_eq!(conflicts, 0);
            assert!(progress.journal.applied.is_empty());
            assert!(progress.journal.pending.is_none());
            assert!(progress.journal.finishing.is_none());
            assert!(progress.append_ready);
            assert_eq!(progress.journal.observations.len(), retry_count);
            let mut expected = observations();
            if let Some(path) = &changed_path {
                expected.get_mut(path).unwrap().entry = remote.entries[path].clone();
            }
            assert_eq!(
                serde_json::to_value(&progress.journal.observations).unwrap(),
                serde_json::to_value(&expected).unwrap()
            );
            let appends = retry_count != 0 && (!deduplicates || changed);
            let suffix = if appends {
                frame(
                    sequence,
                    &serde_json::to_vec(&Event::Observe(expected)).unwrap(),
                )
                .unwrap()
            } else {
                Vec::new()
            };
            if retry_count == 0 {
                assert!(
                    storage::read_optional(&fixture.state, &progress.name)
                        .unwrap()
                        .is_none()
                );
            } else {
                let actual = journal_bytes(&fixture);
                assert_eq!(&actual[initial_length as usize..], suffix);
                assert_eq!(actual.len() as u64, progress.file_length);
            }
            assert_eq!(written, suffix.len() as u64);
            assert_eq!(progress.file_length, initial_length + written);
            assert_eq!(progress.next_sequence, sequence + u64::from(appends));
            let (_, output_hash) = json_digest_to(std::io::sink(), &merged, u64::MAX).unwrap();
            let (_, observation_hash) =
                json_digest_to(std::io::sink(), &progress.journal.observations, u64::MAX).unwrap();
            let prior = serde_json::to_value(&progress.journal).unwrap();
            drop(progress);
            let reopened = fixture.open(&base);
            assert_eq!(serde_json::to_value(&reopened.journal).unwrap(), prior);
            assert!(reopened.append_ready);
            println!(
                "preparation={selection} retry={case} changed={changed} entries={count} retry_entries={retry_count} preparation_us={} cpu_ticks={cpu} append_written_bytes={written} output_sha256={} observations_sha256={} append_sha256={} setup_hwm_kib={setup_hwm_kib} rss_kib={rss_kib} {hwm}",
                elapsed.as_micros(),
                hex::encode(output_hash),
                hex::encode(observation_hash),
                digest(&suffix)
            );
        }

        // Frozen R80 observer: only the receiver is renamed. Shared current append/codec.
        fn pre_r81_observe(
            progress: &mut Progress,
            local: &mut Manifest,
            raw: &Manifest,
            base: &Manifest,
            origin: &str,
            now: u64,
        ) -> Result<()> {
            progress.ensure_ready()?;
            let previous = &progress.journal.observations;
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
                    raw.entries.get(&path)
                } else {
                    local.entries.get(&path)
                };
                let entry = match (scanned, retained) {
                    // An outgoing entry can be published before the final baseline
                    // is saved. Retain that local intent so a later deletion or
                    // reversion is not mistaken for an unchanged/remote-only path.
                    // Stable content was normalized to the baseline before observe.
                    (Some(current), None) if before != Some(current) => current.clone(),
                    (Some(current), Some(observed)) if same_content(current, &observed.entry) => {
                        observed.entry.clone()
                    }
                    (Some(current), Some(observed)) => {
                        let mut current = current.clone();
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
            if progress.record_may_exist || !observations.is_empty() {
                progress.append(Event::Observe(observations))?;
            }
            Ok(())
        }

        type Observer =
            fn(&mut Progress, &mut Manifest, &Manifest, &Manifest, &str, u64) -> Result<()>;

        #[derive(Debug, PartialEq)]
        struct Outcome {
            local: Manifest,
            journal: serde_json::Value,
            bytes: Option<Vec<u8>>,
            error: Option<String>,
            append_ready: bool,
            record_may_exist: bool,
            file_length: u64,
            next_sequence: u64,
            written_bytes: u64,
        }

        fn assert_same_observation_state(actual: &Outcome, expected: &Outcome) {
            assert_eq!(actual.local, expected.local);
            assert_eq!(actual.journal, expected.journal);
            assert_eq!(actual.error, expected.error);
            assert_eq!(actual.append_ready, expected.append_ready);
            assert_eq!(actual.record_may_exist, expected.record_may_exist);
        }

        fn outcome(
            fixture: &Fixture,
            progress: &Progress,
            local: Manifest,
            result: Result<()>,
            written_bytes: u64,
        ) -> Outcome {
            Outcome {
                local,
                journal: serde_json::to_value(&progress.journal).unwrap(),
                bytes: storage::read_optional(&fixture.state, &progress.name).unwrap(),
                error: result.err().map(|error| error.to_string()),
                append_ready: progress.append_ready,
                record_may_exist: progress.record_may_exist,
                file_length: progress.file_length,
                next_sequence: progress.next_sequence,
                written_bytes,
            }
        }

        fn reset_progress(
            fixture: &Fixture,
            base: &Manifest,
            previous: Option<&BTreeMap<String, Observation>>,
        ) -> Progress {
            storage::remove(&fixture.state, &format!("applied-{SET}.json")).unwrap();
            let mut progress = fixture.open(base);
            if let Some(previous) = previous {
                progress.append(Event::Observe(previous.clone())).unwrap();
            }
            progress
        }

        #[test]
        fn borrowed_observe_matches_legacy_selection_and_empty_record_behavior() {
            let fixture = Fixture::new();
            let original = entry(b"original", 10);
            let observed = entry(b"observed", 20);
            let changed = entry(b"changed", 5);
            let base = Manifest {
                entries: [
                    "same",
                    "retained",
                    "changed",
                    "deleted",
                    "already-deleted",
                    "recreated",
                    "base-deletion",
                    "stale",
                ]
                .into_iter()
                .map(|path| (path.into(), original.clone()))
                .chain([("base-tombstone".into(), tombstone(10))])
                .collect(),
            };
            let local = Manifest {
                entries: ["same", "retained", "changed", "recreated"]
                    .into_iter()
                    .map(|path| (path.into(), original.clone()))
                    .chain([
                        ("new".into(), changed.clone()),
                        ("stale".into(), changed.clone()),
                    ])
                    .collect(),
            };
            let raw = Manifest {
                entries: BTreeMap::from([
                    ("same".into(), changed.clone()),
                    ("retained".into(), entry(b"observed", 99)),
                    ("changed".into(), changed.clone()),
                    ("recreated".into(), original.clone()),
                    ("new".into(), observed.clone()),
                    ("stale".into(), observed.clone()),
                    ("raw-only".into(), observed.clone()),
                ]),
            };
            let previous = [
                "retained",
                "changed",
                "deleted",
                "already-deleted",
                "recreated",
                "stale",
                "orphan",
                "stale-orphan",
            ]
            .into_iter()
            .map(|path| {
                let before = match path {
                    "orphan" => None,
                    "stale" => Some(entry(b"older baseline", 9)),
                    _ => Some(original.clone()),
                };
                let value = if matches!(path, "already-deleted" | "recreated") {
                    tombstone(20)
                } else {
                    observed.clone()
                };
                (
                    path.into(),
                    Observation {
                        before,
                        entry: value,
                    },
                )
            })
            .collect();
            let mut expected = None;
            for observe in [legacy_observe as Observer, Progress::observe] {
                let mut progress = reset_progress(&fixture, &base, Some(&previous));
                let mut normalized = local.clone();
                let writes = storage::durability_writes::Recorder::start();
                let result = observe(&mut progress, &mut normalized, &raw, &base, "b", 40);
                let written = writes.bytes();
                drop(writes);
                assert!(result.is_ok());
                let mut revised = changed.clone();
                revised.modified_ms = 21;
                let mut recreated = original.clone();
                recreated.modified_ms = 21;
                let wanted = Manifest {
                    entries: BTreeMap::from([
                        ("same".into(), original.clone()),
                        ("retained".into(), observed.clone()),
                        ("changed".into(), revised),
                        ("deleted".into(), tombstone(40)),
                        ("already-deleted".into(), tombstone(20)),
                        ("recreated".into(), recreated),
                        ("base-deletion".into(), tombstone(40)),
                        ("new".into(), changed.clone()),
                        ("stale".into(), changed.clone()),
                        ("orphan".into(), tombstone(40)),
                    ]),
                };
                assert_eq!(normalized, wanted);
                assert_eq!(
                    progress.journal.observations.len(),
                    wanted.entries.len() - 1
                );
                assert!(!progress.journal.observations.contains_key("same"));
                let actual = outcome(&fixture, &progress, normalized, result, written);
                assert_eq!(
                    serde_json::to_value(decode_log(actual.bytes.as_ref().unwrap()).unwrap())
                        .unwrap(),
                    actual.journal
                );
                if let Some(expected) = &expected {
                    assert_eq!(&actual, expected);
                } else {
                    expected = Some(actual);
                }
            }

            // An existing empty record remains present without another Observe;
            // a never-used journal stays absent. Raw-only keys are ignored.
            for existing in [false, true] {
                for changed_scan in [false, true] {
                    let mut expected = None;
                    for (observe, deduplicates) in [
                        (legacy_observe as Observer, false),
                        (Progress::observe, true),
                    ] {
                        let empty = BTreeMap::new();
                        let mut progress =
                            reset_progress(&fixture, &base, existing.then_some(&empty));
                        let mut local = base.clone();
                        if changed_scan {
                            local.entries.insert("same".into(), changed.clone());
                        }
                        let expected_local = local.clone();
                        let prefix =
                            storage::read_optional(&fixture.state, &progress.name).unwrap();
                        let writes = storage::durability_writes::Recorder::start();
                        let result = observe(&mut progress, &mut local, &raw, &base, "b", 40);
                        let written = writes.bytes();
                        drop(writes);
                        assert!(result.is_ok());
                        assert_eq!(local, expected_local);
                        assert_eq!(
                            progress.journal.observations.len(),
                            usize::from(changed_scan)
                        );
                        assert_eq!(written != 0, changed_scan || (existing && !deduplicates));
                        let actual = outcome(&fixture, &progress, local, result, written);
                        assert_eq!(actual.bytes.is_some(), existing || changed_scan);
                        if deduplicates && !changed_scan {
                            assert_eq!(actual.bytes, prefix);
                        }
                        if let Some(expected) = &expected {
                            if existing && !changed_scan {
                                assert_same_observation_state(&actual, expected);
                            } else {
                                assert_eq!(&actual, expected);
                            }
                        } else {
                            expected = Some(actual);
                        }
                    }
                }
            }
        }

        #[test]
        fn ordered_observations_preserve_interleaved_keys_and_durable_bytes() {
            let fixture = Fixture::new();
            let paths = ["a", "b", "d", "e", "m", "n", "é", "Ω", "雪"];
            for rotation in 0..7 {
                for stale in [false, true] {
                    let mut base = Manifest::default();
                    let mut local = Manifest::default();
                    let mut raw = Manifest::default();
                    let mut previous = BTreeMap::new();
                    for (index, path) in paths.iter().enumerate() {
                        let membership = (index + rotation) % 7 + 1;
                        if membership & 1 != 0 {
                            base.entries.insert((*path).into(), entry(b"baseline", 10));
                        }
                        if membership & 2 != 0 {
                            let value = match index % 3 {
                                0 => entry(b"baseline", 10),
                                1 => entry(b"local edit", 20),
                                _ => tombstone(20),
                            };
                            local.entries.insert((*path).into(), value);
                        }
                        if membership & 4 != 0 {
                            let before = if stale && index % 2 == 0 {
                                Some(entry(b"older predecessor", 1))
                            } else {
                                base.entries.get(*path).cloned()
                            };
                            previous.insert(
                                (*path).into(),
                                Observation {
                                    before,
                                    entry: entry(b"observed", 30),
                                },
                            );
                        }
                        if index % 3 != 0 {
                            let bytes: &[u8] = if index % 2 == 0 {
                                b"observed"
                            } else {
                                b"changed after observation"
                            };
                            raw.entries.insert((*path).into(), entry(bytes, 5));
                        }
                    }
                    raw.entries.insert("raw-only".into(), entry(b"ignored", 99));
                    // Force a changed observation map so both selectors append;
                    // dedicated dedup tests cover the no-write case separately.
                    local.entries.insert("new-marker".into(), entry(b"new", 20));
                    let mut expected = None;
                    for observe in [legacy_observe as Observer, Progress::observe] {
                        let mut progress = reset_progress(&fixture, &base, Some(&previous));
                        let mut normalized = local.clone();
                        let writes = storage::durability_writes::Recorder::start();
                        let result = observe(&mut progress, &mut normalized, &raw, &base, "b", 40);
                        let written = writes.bytes();
                        drop(writes);
                        assert!(result.is_ok());
                        assert!(!progress.journal.observations.contains_key("raw-only"));
                        let actual = outcome(&fixture, &progress, normalized, result, written);
                        assert_eq!(
                            serde_json::to_value(
                                decode_log(actual.bytes.as_ref().unwrap()).unwrap()
                            )
                            .unwrap(),
                            actual.journal,
                        );
                        if let Some(expected) = &expected {
                            assert_eq!(&actual, expected, "rotation={rotation}, stale={stale}");
                        } else {
                            expected = Some(actual);
                        }
                    }
                }
            }
        }

        #[test]
        fn borrowed_observe_preserves_error_prefix_and_failed_append_state() {
            let fixture = Fixture::new();
            for (failure, missing_prefix) in [
                "retained-revision",
                "baseline-revision",
                "invalid-entry",
                "log-limit",
                "write",
            ]
            .into_iter()
            .flat_map(|failure| [false, true].map(move |missing| (failure, missing)))
            {
                let mut base = Manifest {
                    entries: ["a", "z", "zz"]
                        .into_iter()
                        .map(|path| (path.into(), entry(b"original", 10)))
                        .collect(),
                };
                let mut previous: BTreeMap<String, Observation> = base
                    .entries
                    .iter()
                    .map(|(path, value)| {
                        (
                            path.clone(),
                            Observation {
                                before: Some(value.clone()),
                                entry: entry(b"observed", 20),
                            },
                        )
                    })
                    .collect();
                let mut local = base.clone();
                if missing_prefix {
                    local.entries.remove("a");
                }
                let mut raw = Manifest {
                    entries: BTreeMap::from([
                        ("a".into(), entry(b"observed", 99)),
                        ("z".into(), entry(b"changed", 5)),
                        ("zz".into(), entry(b"later", 30)),
                    ]),
                };
                match failure {
                    "retained-revision" => {
                        previous.get_mut("z").unwrap().entry.modified_ms = i64::MAX as u64;
                    }
                    "baseline-revision" => {
                        base.entries.get_mut("z").unwrap().modified_ms = i64::MAX as u64;
                        previous.remove("z");
                        local.entries.remove("z");
                        raw.entries.remove("z");
                    }
                    "invalid-entry" => {
                        previous.remove("z");
                        local.entries.get_mut("z").unwrap().origin.clear();
                    }
                    _ => {}
                }
                let mut expected = None;
                for observe in [legacy_observe as Observer, Progress::observe] {
                    let mut progress = reset_progress(&fixture, &base, Some(&previous));
                    let prefix = journal_bytes(&fixture);
                    let prior = serde_json::to_value(&progress.journal).unwrap();
                    let sequence = progress.next_sequence;
                    if failure == "log-limit" {
                        progress.log_limit = progress.file_length;
                    }
                    let fault = (failure == "write").then(|| {
                        storage::append_write_fault::Failure::start(
                            &fixture.state,
                            &progress.name,
                            FRAME_HEADER + 71,
                        )
                        .unwrap()
                    });
                    let mut normalized = local.clone();
                    let writes = storage::durability_writes::Recorder::start();
                    let result = observe(&mut progress, &mut normalized, &raw, &base, "b", 40);
                    let written = writes.bytes();
                    drop(writes);
                    assert!(result.is_err(), "{failure}");
                    assert_eq!(normalized.entries["a"], entry(b"observed", 20));
                    let preparation_failed = matches!(
                        failure,
                        "retained-revision" | "baseline-revision" | "invalid-entry"
                    );
                    if preparation_failed {
                        assert_eq!(normalized.entries.get("z"), local.entries.get("z"));
                        assert_eq!(normalized.entries["zz"], local.entries["zz"]);
                    } else {
                        assert_eq!(normalized.entries["z"], entry(b"changed", 21));
                        assert_eq!(normalized.entries["zz"], entry(b"later", 30));
                    }
                    if failure.ends_with("revision") {
                        assert!(matches!(&result, Err(Error::Centeral(message))
                            if message == "sync revision cannot advance"));
                    }
                    assert_eq!(serde_json::to_value(&progress.journal).unwrap(), prior);
                    assert_eq!(progress.file_length, prefix.len() as u64);
                    assert_eq!(progress.next_sequence, sequence);
                    assert_eq!(progress.append_ready, failure != "write");
                    if let Some(fault) = &fault {
                        assert!(matches!(&result, Err(Error::Io(_))));
                        assert_eq!(fault.counts().1, 1);
                        assert_eq!(written, (FRAME_HEADER + 71) as u64);
                        let partial = journal_bytes(&fixture);
                        assert_eq!(&partial[..prefix.len()], prefix.as_slice());
                        assert_eq!(partial.len(), prefix.len() + FRAME_HEADER + 71);
                        assert!(
                            progress
                                .observe(&mut normalized, &raw, &base, "b", 50)
                                .is_err()
                        );
                        assert_eq!(journal_bytes(&fixture), partial);
                        assert_eq!(fault.counts().1, 1);
                    } else {
                        assert_eq!(written, 0);
                        assert_eq!(journal_bytes(&fixture), prefix);
                    }
                    drop(fault);
                    let actual = outcome(&fixture, &progress, normalized, result, written);
                    drop(progress);
                    let reopened = fixture.open(&base);
                    assert!(reopened.append_ready);
                    assert_eq!(serde_json::to_value(&reopened.journal).unwrap(), prior);
                    assert_eq!(
                        journal_bytes(&fixture),
                        checkpoint(&decode_log(&prefix).unwrap()).unwrap()
                    );
                    if let Some(expected) = &expected {
                        assert_eq!(&actual, expected, "{failure}");
                    } else {
                        expected = Some(actual);
                    }
                }
            }
        }

        #[cfg(all(target_os = "linux", not(debug_assertions)))]
        #[test]
        #[ignore = "one R74_OBSERVER=legacy|candidate selection per fresh release process"]
        fn repeated_observation_workload() {
            let selection =
                std::env::var("R74_OBSERVER").expect("set R74_OBSERVER=legacy|candidate");
            let observe: Observer = match selection.as_str() {
                "legacy" => legacy_observe,
                "candidate" => Progress::observe,
                _ => panic!("R74_OBSERVER must be legacy or candidate"),
            };
            let count: usize = std::env::var("R74_OBSERVE_ENTRIES")
                .unwrap_or_else(|_| "32000".into())
                .parse()
                .unwrap();
            assert!(count > 0);
            let case = std::env::var("R74_OBSERVE_CASE").unwrap_or_else(|_| "stable".into());
            assert!(matches!(case.as_str(), "stable" | "mixed"));
            let fixture = Fixture::new();
            let original = entry(b"original", 10);
            let observed = entry(b"observed", 20);
            let changed = entry(b"changed", 30);
            let path_for = |index| format!("documents/item-{index:012}.txt");
            let base = Manifest {
                entries: (0..count)
                    .map(|index| (path_for(index), original.clone()))
                    .collect(),
            };
            let mut progress = fixture.open(&base);
            // Both selectors start with the same durable observations and use
            // the same production append, serialization and filesystem code.
            progress
                .append(Event::Observe(
                    base.entries
                        .iter()
                        .map(|(path, value)| {
                            (
                                path.clone(),
                                Observation {
                                    before: Some(value.clone()),
                                    entry: observed.clone(),
                                },
                            )
                        })
                        .collect(),
                ))
                .unwrap();
            let raw = Manifest {
                entries: (0..count)
                    .filter_map(|index| {
                        let value = match (case.as_str(), index % 16) {
                            ("mixed", 1) => return None,
                            ("mixed", 2) => &changed,
                            ("mixed", 3) => &original,
                            _ => &observed,
                        };
                        Some((path_for(index), value.clone()))
                    })
                    .collect(),
            };
            let mut local = raw.clone();
            let cpu_ticks = || {
                let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
                let fields: Vec<_> = stat
                    .rsplit_once(") ")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .collect();
                fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
            };
            let initial_length = progress.file_length;
            let writes = storage::durability_writes::Recorder::start();
            let before_cpu = cpu_ticks();
            let started = std::time::Instant::now();
            observe(&mut progress, &mut local, &raw, &base, "b", 40).unwrap();
            let elapsed = started.elapsed();
            let cpu = cpu_ticks() - before_cpu;
            let written = writes.bytes();
            drop(writes);
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            let hwm = status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .unwrap();

            // Validate after measuring, without running the other observer or
            // materializing a second serialized journal in this process.
            assert_eq!(local.entries.len(), count);
            assert_eq!(progress.journal.observations.len(), count);
            assert!(progress.journal.applied.is_empty());
            assert!(progress.journal.pending.is_none());
            assert!(progress.journal.finishing.is_none());
            assert!(progress.append_ready);
            assert_eq!(written, progress.file_length - initial_length);
            assert_eq!(
                progress.file_length,
                storage::read_name(&fixture.state, &progress.name)
                    .unwrap()
                    .metadata()
                    .unwrap()
                    .len()
            );
            let deleted = tombstone(40);
            let mut reverted = original.clone();
            reverted.modified_ms = 21;
            for (index, (path, value)) in progress.journal.observations.iter().enumerate() {
                assert_eq!(path, &path_for(index));
                assert_eq!(value.before.as_ref(), Some(&original));
                let expected = match (case.as_str(), index % 16) {
                    ("mixed", 1) => &deleted,
                    ("mixed", 2) => &changed,
                    ("mixed", 3) => &reverted,
                    _ => &observed,
                };
                assert_eq!(&value.entry, expected);
                assert_eq!(local.entries.get(path), Some(expected));
            }
            let (json_bytes, json_hash) =
                json_digest_to(std::io::sink(), &progress.journal.observations, u64::MAX).unwrap();
            println!(
                "observer={selection} case={case} entries={count} measured_observations=1 observe_us={} cpu_ticks={cpu} append_written_bytes={written} observations_json_bytes={json_bytes} observations_sha256={} {hwm}",
                elapsed.as_micros(),
                hex::encode(json_hash)
            );
        }

        // Frozen pre-R74 selection logic; append and its durable I/O are shared.
        fn legacy_observe(
            progress: &mut Progress,
            local: &mut Manifest,
            raw: &Manifest,
            base: &Manifest,
            origin: &str,
            now: u64,
        ) -> Result<()> {
            progress.ensure_ready()?;
            let previous = progress.journal.observations.clone();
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
            if progress.record_may_exist || !observations.is_empty() {
                progress.append(Event::Observe(observations))?;
            }
            Ok(())
        }
    }

    // Stable baseline APIs keep this small-event workload identical before/after streaming.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "local Begin/Commit CPU workload; run one fresh process"]
    fn small_mutation_journal_workload() {
        let cpu_ticks = || {
            let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
            let fields = stat
                .rsplit_once(") ")
                .unwrap()
                .1
                .split_whitespace()
                .collect::<Vec<_>>();
            fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
        };
        let fixture = Fixture::new();
        let base = Manifest::default();
        let mut progress = fixture.open(&base);
        let writes = storage::durability_writes::Recorder::start();
        let started_cpu = cpu_ticks();
        let started = std::time::Instant::now();
        for index in 0..2048 {
            let value = tombstone(20 + index);
            progress
                .begin(
                    &fixture.root,
                    "removed.txt",
                    "removed.txt",
                    None,
                    &value,
                    None,
                )
                .unwrap();
            progress.commit().unwrap();
        }
        let elapsed = started.elapsed();
        let cpu = cpu_ticks() - started_cpu;
        let written = writes.bytes();
        drop(writes);
        let log_bytes = progress.file_length;
        assert_eq!(written, log_bytes);
        assert_eq!(progress.journal.applied.len(), 1);
        assert_eq!(
            progress.journal.applied["removed.txt"].applied,
            tombstone(20 + 2047)
        );
        assert!(progress.journal.pending.is_none());
        assert!(identity_at(&fixture.root, "removed.txt").unwrap().is_none());
        drop(progress);
        let reopened = fixture.open(&base);
        assert_eq!(reopened.journal.applied.len(), 1);
        assert_eq!(
            reopened.journal.applied["removed.txt"].applied,
            tombstone(20 + 2047)
        );
        assert!(reopened.journal.pending.is_none());
        assert!(reopened.file_length < log_bytes);
        println!(
            "pairs=2048 retained_paths=1 log_bytes={log_bytes} append_written_bytes={written} append_elapsed_ms={} append_cpu_ticks={cpu} append_elapsed_ns={}",
            elapsed.as_millis(),
            elapsed.as_nanos()
        );
    }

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
    fn offline_listing_preserves_history_and_appends_first_journal_occurrences_per_set() {
        let store = tempfile::tempdir().unwrap();
        let config = store.path().canonicalize().unwrap();
        let roots = tempfile::tempdir().unwrap();
        let roots_dir = roots.path().canonicalize().unwrap();
        let mut engine = crate::SyncEngine::open(config.clone()).unwrap();
        let a = engine
            .attach_set(SET, "first", roots_dir.join("a"), vec![])
            .unwrap();
        let b = engine.add_set("second", roots_dir.join("b"), vec![]).unwrap();
        let strings = |paths: &[&str]| paths.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        engine.config.sets[0].preserved_copies = strings(&["old", "shared", "old"]);
        engine.config.sets[1].preserved_copies = strings(&["z"]);
        engine.persist_config().unwrap();
        let history = engine.sets().to_vec();
        let cfg = config.join("config.json");
        let initial = std::fs::read(&cfg).unwrap();

        // Use the normal checkpoint writer and decoder. Multiple effects may
        // refer to one location; location ordering is not journal-key ordering.
        let state = engine.state_dir().unwrap();
        let make_log = |set: &crate::SyncSet, groups: &[(&str, &[&str])]| {
            let root = storage::directory(&set.local_root, false).unwrap();
            let mut journal = Progress::open(&state, &set.id, &root, &Manifest::default())
                .unwrap()
                .journal;
            for &(key, paths) in groups {
                journal.applied.insert(
                    key.into(),
                    Effect { before: None, applied: tombstone(20), preserved: strings(paths) },
                );
            }
            let mut bytes = Vec::new();
            write_checkpoint(&mut bytes, &FramePlan::new(0, &journal).unwrap()).unwrap();
            (config.join("state").join(format!("applied-{}.json", set.id)), bytes)
        };
        let (first_log, first_bytes) = make_log(
            &a,
            &[("b", &["a", "Z", "e\u{301}", "é"]), ("a", &["z", "shared", "a", "z"])],
        );
        let (second_log, second_bytes) = make_log(&b, &[("a", &["z"])]);
        std::fs::write(&first_log, &first_bytes).unwrap();
        std::fs::write(&second_log, &first_bytes).unwrap(); // Valid earlier set, wrong identity in the second.
        let error = engine.reload_config().unwrap_err().to_string();
        assert!(error.contains(&b.id) && error.contains("recovery data has been kept"), "{error}");
        assert_eq!(engine.sets(), history.as_slice(), "no partially projected config");
        assert_eq!(std::fs::read(&second_log).unwrap(), first_bytes);
        std::fs::write(&second_log, &second_bytes).unwrap();
        drop(engine);

        std::fs::rename(&a.local_root, roots_dir.join("offline")).unwrap();
        let mut expected = history;
        expected[0].preserved_copies.extend(strings(&["z", "a", "Z", "e\u{301}", "é"]));
        let mut reopened = crate::SyncEngine::open(config.clone()).unwrap();
        assert_eq!(reopened.sets(), expected.as_slice());
        assert!(reopened.reload_config().unwrap(), "first set changed; second did not");
        assert_eq!(reopened.into_sets(), expected);
        assert_eq!(std::fs::read(&cfg).unwrap(), initial);
        assert_eq!(std::fs::read(&first_log).unwrap(), first_bytes);
        assert_eq!(std::fs::read(&second_log).unwrap(), second_bytes);
        assert!(!a.local_root.exists());

        // Simulate materialization, then a later catalog edit while the same logs remain.
        let mut current = crate::SyncEngine::open(config).unwrap();
        current.persist_config().unwrap();
        assert!(!current.reload_config().unwrap(), "all recovered locations already listed");
        current.config.sets[1].preserved_copies.clear();
        current.persist_config().unwrap();
        assert!(current.reload_config().unwrap(), "singleton missing only from its own set");
        assert_eq!(current.sets(), expected.as_slice());

        // Both projections must run even after the first set reports a change.
        assert_eq!(current.config.sets[0].preserved_copies.pop().as_deref(), Some("é"));
        current.config.sets[1].preserved_copies.clear();
        current.persist_config().unwrap();
        let writes = storage::durability_writes::Recorder::start();
        assert!(current.reload_config().unwrap());
        assert_eq!(writes.bytes(), 0);
        assert_eq!(current.into_sets(), expected);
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
        assert_eq!(*progress.overlay(&baseline), manifest(latest));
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
            *first.overlay(&baseline),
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
        assert_eq!(*reopened.overlay(&baseline), baseline);
    }

    #[test]
    fn delete_local_retries_when_user_removes_scanned_file_before_begin() {
        let fixture = Fixture::new();
        fixture.root.write("a.txt", b"old").unwrap();
        let baseline = save_delete_baseline(&fixture);
        let incoming = manifest(tombstone(11));
        let mut scanned = crate::scan_directory(&fixture.root, "c").unwrap();
        crate::preserve_unchanged_metadata(&mut scanned, &baseline).unwrap();
        assert_eq!(scanned, baseline);
        let (merged, actions, _) = crate::merge_manifests(&baseline, &scanned, &incoming, "c", 20);
        assert_eq!(actions, [crate::Action::DeleteLocal("a.txt".into())]);

        let mut progress = fixture.open(&baseline);
        fixture.root.remove_file("a.txt").unwrap();
        let error = progress
            .begin_delete_local(
                &fixture.root,
                "a.txt",
                baseline.entries.get("a.txt"),
                &merged.entries["a.txt"],
            )
            .unwrap_err();
        assert!(matches!(error, Error::Centeral(message) if
            message.contains("a.txt") && message.contains("retry")));
        assert!(progress.journal.pending.is_none());
        assert!(!has_pending(&fixture.state, SET).unwrap());
        drop(progress);
        assert_delete_retry(&fixture, &baseline, &incoming, None);
    }

    #[test]
    fn publication_begin_still_accepts_absent_and_existing_destinations() {
        for exists in [false, true] {
            let fixture = Fixture::new();
            let baseline = save_delete_baseline(&fixture);
            if exists {
                fixture.root.write("a.txt", b"old").unwrap();
            }
            let original = identity_at(&fixture.root, "a.txt").unwrap();
            let stage = storage::Temporary::new(&fixture.root).unwrap();
            let file = stage.file.as_ref().unwrap();
            let mut progress = fixture.open(&baseline);
            progress
                .begin(
                    &fixture.root,
                    "a.txt",
                    "a.txt",
                    baseline.entries.get("a.txt"),
                    &entry(b"", 20),
                    Some(file.metadata().unwrap()),
                )
                .unwrap();
            let pending = decode_log(&journal_bytes(&fixture))
                .unwrap()
                .pending
                .unwrap();
            assert_eq!(pending.original, original);
            assert_eq!(
                pending.publication,
                Some(Identity::of(file.metadata().unwrap()))
            );
        }
    }

    #[test]
    fn legacy_delete_begin_without_a_move_recovers_absence_and_recreated_file() {
        for original_exists in [false, true] {
            for replacement in [None, Some(b"user recreation".as_slice())] {
                let fixture = Fixture::new();
                let baseline = save_delete_baseline(&fixture);
                let incoming = manifest(tombstone(11));
                if original_exists {
                    fixture.root.write("a.txt", b"old").unwrap();
                }
                write_legacy_delete_begin(&fixture, &baseline, "a.txt");
                if let Some(contents) = replacement {
                    // Allocate the replacement while the original still owns its inode.
                    fixture.root.write("replacement", contents).unwrap();
                }
                if original_exists {
                    fixture.root.remove_file("a.txt").unwrap();
                }
                if replacement.is_some() {
                    fixture
                        .root
                        .rename("replacement", &fixture.root, "a.txt")
                        .unwrap();
                }
                assert_delete_retry(&fixture, &baseline, &incoming, replacement);
            }
        }
    }

    fn write_legacy_delete_begin(fixture: &Fixture, baseline: &Manifest, path: &str) {
        // Pin the old on-disk Begin independently of today's begin() policy.
        let begin = serde_json::json!({
            "event": "begin",
            "data": {
                "path": path, "physical": path,
                "effect": {
                    "before": baseline.entries[path], "applied": tombstone(11), "preserved": []
                },
                "original": identity_at(&fixture.root, path).unwrap(),
                "publication": null, "backup": null
            }
        });
        let mut bytes = checkpoint(&fixture.open(baseline).journal).unwrap();
        bytes.extend(frame(1, &serde_json::to_vec(&begin).unwrap()).unwrap());
        replace_journal(fixture, &bytes);
    }

    #[test]
    fn legacy_absent_original_with_registered_backup_keeps_moved_bytes_and_witness() {
        let fixture = Fixture::new();
        let baseline = save_delete_baseline(&fixture);
        write_legacy_delete_begin(&fixture, &baseline, "a.txt");
        // The user restores the scanned bytes after Begin. Verification can now claim them.
        fixture.root.write("a.txt", b"old").unwrap();
        let mut progress = fixture.open(&baseline);
        let location = crate::FileVerification::default()
            .preserve_current_with(
                &fixture.root,
                "a.txt",
                baseline.entries.get("a.txt"),
                |claim| progress.backup(claim),
            )
            .unwrap()
            .unwrap()
            .location;
        drop(progress);
        let registered = decode_log(&journal_bytes(&fixture))
            .unwrap()
            .pending
            .unwrap();
        assert!(registered.original.is_none());
        assert!(registered.backup.is_some());
        for _ in 0..2 {
            let mut reopened = fixture.open(&baseline);
            let before = journal_bytes(&fixture);
            assert!(reopened.recover(&fixture.root).is_err());
            assert_eq!(journal_bytes(&fixture), before);
            assert!(has_pending(&fixture.state, SET).unwrap());
            assert_eq!(*reopened.overlay(&baseline), baseline);
            assert!(reopened.preserved().is_empty());
            assert_eq!(fixture.root.read(&location).unwrap(), b"old");
            assert!(
                storage::read_optional(&fixture.root, "a.txt")
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_delete_without_backup_checks_physical_path_before_discard() {
        let fixture = Fixture::new();
        let path = "folder/a.txt";
        let baseline = Manifest {
            entries: BTreeMap::from([(path.into(), entry(b"old", 10))]),
        };
        fixture.root.create_dir("folder").unwrap();
        write_legacy_delete_begin(&fixture, &baseline, path);
        fixture.root.remove_dir("folder").unwrap();
        fixture.root.write("folder", b"user file").unwrap();
        let mut reopened = fixture.open(&baseline);
        let before = journal_bytes(&fixture);
        let Error::Io(lookup) = identity_at(&fixture.root, path).unwrap_err() else {
            panic!("expected an I/O error walking through a regular file");
        };
        assert!(
            matches!(reopened.recover(&fixture.root), Err(Error::Io(e)) if e.kind() == lookup.kind())
        );
        assert_eq!(journal_bytes(&fixture), before);
        assert_eq!(fixture.root.read("folder").unwrap(), b"user file");

        fixture.root.remove_file("folder").unwrap();
        let mut retry = fixture.open(&baseline);
        retry.recover(&fixture.root).unwrap();
        assert!(!has_pending(&fixture.state, SET).unwrap());
        assert_eq!(*retry.overlay(&baseline), baseline);
    }

    fn save_delete_baseline(fixture: &Fixture) -> Manifest {
        let baseline = manifest(entry(b"old", 10));
        storage::atomic_write(
            &fixture.state,
            &format!("{SET}.json"),
            &serde_json::to_vec(&baseline).unwrap(),
        )
        .unwrap();
        baseline
    }

    fn assert_delete_retry(
        fixture: &Fixture,
        baseline: &Manifest,
        incoming: &Manifest,
        replacement: Option<&[u8]>,
    ) {
        let name = format!("{SET}.json");
        let saved: Manifest = serde_json::from_slice(&fixture.state.read(&name).unwrap()).unwrap();
        assert_eq!(&saved, baseline);
        let mut retry = fixture.open(&saved);
        retry.recover(&fixture.root).unwrap();
        assert_eq!(&*retry.overlay(baseline), baseline);
        assert!(retry.preserved().is_empty());
        assert!(!has_pending(&fixture.state, SET).unwrap());
        assert_eq!(
            storage::read_optional(&fixture.root, "a.txt")
                .unwrap()
                .as_deref(),
            replacement
        );

        let mut local = crate::scan_directory(&fixture.root, "c").unwrap();
        let raw = retry.raw_observations(&local, baseline);
        crate::preserve_unchanged_metadata(&mut local, baseline).unwrap();
        retry.observe(&mut local, &raw, baseline, "c", 30).unwrap();
        let observed = &local.entries["a.txt"];
        assert_eq!(observed.origin, "c");
        let expected_action = match replacement {
            Some(bytes) => {
                assert!(!observed.deleted);
                assert_eq!(observed.content_hash, digest(bytes));
                crate::Action::Upload("a.txt".into())
            }
            None => {
                assert!(observed.deleted);
                assert_eq!(observed.modified_ms, 30);
                crate::Action::DeleteRemote("a.txt".into())
            }
        };
        let (merged, actions, _) = crate::merge_manifests(baseline, &local, incoming, "c", 30);
        assert_eq!(actions, [expected_action]);
        assert_eq!(merged, local);
        assert_eq!(&*retry.overlay(baseline), baseline);
        retry.finish(&merged).unwrap();
        storage::atomic_write(&fixture.state, &name, &serde_json::to_vec(&merged).unwrap())
            .unwrap();
        drop(retry);

        let saved: Manifest = serde_json::from_slice(&fixture.state.read(&name).unwrap()).unwrap();
        assert_eq!(saved, merged);
        let mut reopened = fixture.open(&saved);
        reopened.recover(&fixture.root).unwrap();
        assert_eq!(*reopened.overlay(&saved), saved);
        assert!(reopened.preserved().is_empty());
        assert!(
            storage::read_optional(&fixture.state, &format!("applied-{SET}.json"))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            storage::read_optional(&fixture.root, "a.txt")
                .unwrap()
                .as_deref(),
            replacement
        );
        assert_eq!(
            fixture.root.entries().unwrap().count(),
            usize::from(replacement.is_some())
        );
    }

    #[test]
    fn moved_original_recovers_exact_applied_revision_and_retires_after_final_save() {
        let fixture = Fixture::new();
        storage::atomic_write(&fixture.root, "a.txt", b"old").unwrap();
        let original = Identity::of(fixture.root.metadata("a.txt").unwrap());
        let baseline = manifest(entry(b"old", 10));
        let applied = tombstone(20);
        let mut progress = fixture.open(&baseline);
        progress
            .begin_delete_local(
                &fixture.root,
                "a.txt",
                baseline.entries.get("a.txt"),
                &applied,
            )
            .unwrap();
        let pending = decode_log(&journal_bytes(&fixture))
            .unwrap()
            .pending
            .unwrap();
        assert_eq!(pending.original, Some(original));
        assert!(pending.publication.is_none());
        let claim = storage::claim_with(&fixture.root, "a.txt", "", false, |claim| {
            progress.backup(claim)
        })
        .unwrap();
        drop(progress); // Interruption after the actual rename, before commit.
        let mut recovered = fixture.open(&baseline);
        recovered.recover(&fixture.root).unwrap();
        assert_eq!(*recovered.overlay(&baseline), manifest(applied));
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
        assert_eq!(*reopened.overlay(&saved), committed);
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
        assert_eq!(*recovered.overlay(&baseline), manifest(applied.clone()));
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
        assert_eq!(*ambiguous.overlay(&baseline), baseline);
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
            assert_eq!(*recovered.overlay(&base), expected);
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
            assert_eq!(*recovered.overlay(&baseline), manifest(expected));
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
        assert_eq!(*reopened.overlay(&saved), committed);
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

    #[test]
    fn bounded_frame_buffer_limits_length_and_capacity_before_growth() {
        for limit in [0, 1, 7, 63, 255, 1025] {
            let mut buffer = FrameBuffer::new(limit);
            for length in 1..=limit {
                buffer.write_all(b"x").unwrap();
                assert_eq!(buffer.bytes.len(), length);
                assert!(buffer.bytes.capacity() <= limit);
            }
            let capacity = buffer.bytes.capacity();
            assert!(buffer.write_all(b"overflow").is_err());
            assert!(buffer.exceeded);
            assert_eq!(buffer.bytes.len(), limit);
            assert_eq!(buffer.bytes.capacity(), capacity);
            assert!(buffer.bytes.iter().all(|byte| *byte == b'x'));
        }
        let value = "quoted \"name\"\\line\n café";
        let legacy = serde_json::to_vec(&value).unwrap();
        let mut exact = FrameBuffer::new(legacy.len());
        serde_json::to_writer(&mut exact, &value).unwrap();
        assert_eq!(exact.bytes, legacy);
        assert!(exact.bytes.capacity() <= legacy.len());
        let mut short = FrameBuffer::new(legacy.len() - 1);
        assert!(serde_json::to_writer(&mut short, &value).is_err());
        assert!(short.exceeded);
        assert!(short.bytes.len() < legacy.len());
        assert!(short.bytes.capacity() < legacy.len());
    }

    #[test]
    fn prefixed_frame_buffer_keeps_payload_limits_and_header_bytes() {
        for limit in [0, 1, 7, 255, 1025] {
            let mut buffer = FrameBuffer {
                bytes: vec![b'h'; FRAME_HEADER],
                limit: FRAME_HEADER + limit,
                exceeded: false,
            };
            for length in 1..=limit {
                buffer.write_all(b"x").unwrap();
                assert_eq!(buffer.bytes.len(), FRAME_HEADER + length);
                assert!(buffer.bytes.capacity() <= FRAME_HEADER + limit);
            }
            let capacity = buffer.bytes.capacity();
            assert!(buffer.write_all(b"x").is_err());
            assert!(buffer.exceeded);
            assert_eq!(buffer.bytes.len(), FRAME_HEADER + limit);
            assert_eq!(buffer.bytes.capacity(), capacity);
            assert!(
                buffer.bytes[..FRAME_HEADER]
                    .iter()
                    .all(|byte| *byte == b'h')
            );
            assert!(
                buffer.bytes[FRAME_HEADER..]
                    .iter()
                    .all(|byte| *byte == b'x')
            );
        }
    }

    #[test]
    fn prepared_frames_keep_exact_bytes_across_small_write_boundaries() {
        for length in [
            0, 1, 147, 148, 149, 255, 256, 32_767, 32_768, 32_769, 65_537,
        ] {
            let value = format!("é\\\"\n{}", "x".repeat(length));
            let encoded = serde_json::to_vec(&value).unwrap();
            for sequence in [0, 17, u64::MAX] {
                let expected = frame(sequence, &encoded).unwrap();
                let plan = FramePlan::new(sequence, &value).unwrap();
                assert_eq!(plan.bytes(), expected.len() as u64);
                let mut actual = Vec::new();
                plan.write(&mut actual).unwrap();
                assert_eq!(actual, expected);
                actual.clear();
                write_checkpoint(&mut actual, &plan).unwrap();
                assert_eq!(&actual[..MAGIC.len()], MAGIC);
                assert_eq!(&actual[MAGIC.len()..], expected);
            }
        }
    }

    #[test]
    fn declared_frame_limits_and_incomplete_tail_do_not_allocate_payload() {
        for length in [MAX_FRAME_BYTES as u64, MAX_FRAME_BYTES as u64 + 1] {
            let mut bytes = frame(1, b"{").unwrap();
            bytes[12..20].copy_from_slice(&length.to_le_bytes());
            let checksum = digest(&bytes[..84]);
            bytes[84..FRAME_HEADER].copy_from_slice(checksum.as_bytes());
            let mut reader = bytes.as_slice();
            let mut remaining = bytes.len() as u64;
            let mut scratch = Vec::new();
            let result = read_frame::<Event>(&mut reader, &mut remaining, 1, &mut scratch);
            if length == MAX_FRAME_BYTES as u64 {
                assert!(result.unwrap().is_none());
                assert_eq!(remaining, 0);
                assert!(reader.is_empty());
            } else {
                assert_eq!(result.err().unwrap().to_string(), limit_error().to_string());
            }
            assert_eq!(scratch.len(), 0);
            assert_eq!(scratch.capacity(), 0);
        }
        let oversized_log = decode_log_reader(&[][..], MAX_LOG_BYTES as u64 + 1);
        assert_eq!(
            oversized_log.err().unwrap().to_string(),
            limit_error().to_string()
        );
    }

    #[test]
    fn frame_payloads_across_eight_mib_serialize_once_and_match_legacy_bytes() {
        struct Counted<'a> {
            value: &'a str,
            calls: &'a std::cell::Cell<usize>,
        }
        impl Serialize for Counted<'_> {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                self.calls.set(self.calls.get() + 1);
                self.value.serialize(serializer)
            }
        }
        let boundary = 8 * 1024 * 1024;
        for length in [boundary - 1, boundary, boundary + 1] {
            let text = "x".repeat(length - 2); // JSON quotes supply the other two bytes.
            let calls = std::cell::Cell::new(0);
            let counted = Counted {
                value: &text,
                calls: &calls,
            };
            let plan = FramePlan::new(17, &counted).unwrap();
            assert_eq!(calls.get(), 1);
            assert_eq!(plan.bytes(), (FRAME_HEADER + length) as u64);
            let mut actual = Vec::new();
            plan.write(&mut actual).unwrap();
            assert_eq!(calls.get(), 1);
            let legacy = frame(17, &serde_json::to_vec(&text).unwrap()).unwrap();
            assert_eq!(actual, legacy);
        }
    }

    #[test]
    fn one_frame_replay_across_eight_mib_preserves_state_and_errors() {
        let fixture = Fixture::new();
        let progress = fixture.open(&Manifest::default());
        let prefix = checkpoint(&progress.journal).unwrap();
        let initial = serde_json::to_value(&progress.journal).unwrap();
        let event = Event::Observe(BTreeMap::from([(
            "note.txt".into(),
            Observation {
                before: None,
                entry: entry(b"note", 20),
            },
        )]));
        let payload = serde_json::to_vec(&event).unwrap();
        let replay = |bytes: &[u8]| {
            let legacy = decode_log(bytes)
                .map(|journal| serde_json::to_value(journal).unwrap())
                .map_err(|error| error.to_string());
            let current = decode_log_reader(bytes, bytes.len() as u64)
                .map(|journal| serde_json::to_value(journal).unwrap())
                .map_err(|error| error.to_string());
            assert_eq!(current, legacy);
            current
        };
        let mut scratch = Vec::new();
        let boundary = 8 * 1024 * 1024;
        for length in [boundary - 1, boundary, boundary + 1] {
            // Legal JSON whitespace controls encoded size without changing the
            // event or adding oversized entries to the retained state.
            let mut padded = payload.clone();
            padded.resize(length, b' ');
            let tail = frame(1, &padded).unwrap();
            drop(padded);
            let mut bytes = prefix.clone();
            bytes.extend_from_slice(&tail);
            let restored = replay(&bytes).unwrap();
            assert_eq!(
                restored["observations"]["note.txt"]["entry"],
                serde_json::to_value(entry(b"note", 20)).unwrap()
            );

            scratch.clear();
            let mut reader = tail.as_slice();
            let mut remaining = tail.len() as u64;
            let decoded: Event = read_frame(&mut reader, &mut remaining, 1, &mut scratch)
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::to_value(decoded).unwrap(),
                serde_json::to_value(&event).unwrap()
            );
            assert_eq!(remaining, 0);
            assert!(reader.is_empty());
            assert!(scratch.capacity() <= MAX_FRAME_BYTES);
            assert_eq!(scratch.len(), length);
            if length == boundary {
                let allocation = scratch.as_ptr();
                let mut reader = tail.as_slice();
                let mut remaining = tail.len() as u64;
                read_frame::<Event>(&mut reader, &mut remaining, 1, &mut scratch)
                    .unwrap()
                    .unwrap();
                assert_eq!(scratch.as_ptr(), allocation, "reuse the same frame scratch");
            }

            for cut in [
                FRAME_HEADER - 1,
                FRAME_HEADER,
                FRAME_HEADER + 17,
                tail.len() - 1,
            ] {
                assert_eq!(replay(&bytes[..prefix.len() + cut]).unwrap(), initial);
            }
            let short_read = decode_log_reader(&bytes[..bytes.len() - 1], bytes.len() as u64);
            assert!(matches!(short_read, Err(Error::Io(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof));

            let mut corrupt = bytes.clone();
            corrupt[prefix.len() + FRAME_HEADER] = b'!';
            assert!(
                replay(&corrupt)
                    .unwrap_err()
                    .contains("frame payload checksum")
            );
            // Rechecksum the malformed JSON: now decoding, rather than its
            // checksum, must fail after consuming the complete frame.
            let malformed = frame(1, &corrupt[prefix.len() + FRAME_HEADER..]).unwrap();
            corrupt.truncate(prefix.len());
            corrupt.extend_from_slice(&malformed);
            let failure = replay(&corrupt).unwrap_err();
            assert!(!failure.contains("frame payload checksum"));
        }
    }

    #[test]
    fn completion_reservations_and_all_event_frames_match_legacy_bytes() {
        let max_backup = Event::Backup(Backup {
            name: format!(".centeralsync-preserved-{}", "f".repeat(32)),
            directory: Identity {
                device: u64::MAX,
                inode: u64::MAX,
                directory: true,
            },
        });
        let finish = Event::Finish("f".repeat(64));
        let legacy_size =
            |event: &Event| frame(0, &serde_json::to_vec(event).unwrap()).unwrap().len() as u64;
        let finish_bytes = legacy_size(&finish);
        let commit_bytes = legacy_size(&Event::Commit).max(legacy_size(&Event::DiscardPending));
        let backup_bytes = legacy_size(&max_backup);
        let begin = Event::Begin(Box::new(Pending {
            path: "removed.txt".into(),
            physical: "removed.txt".into(),
            effect: Effect {
                before: None,
                applied: tombstone(20),
                preserved: Vec::new(),
            },
            original: None,
            publication: None,
            backup: None,
        }));
        for (event, reserved) in [
            (begin, backup_bytes + commit_bytes + finish_bytes),
            (max_backup, commit_bytes + finish_bytes),
            (Event::Commit, finish_bytes),
            (Event::DiscardPending, finish_bytes),
            (Event::Observe(BTreeMap::new()), finish_bytes),
            (finish, 0),
            (
                Event::Rebase {
                    old: "Docs".into(),
                    temporary: format!(".centeralsync-recase-{}", "f".repeat(32)),
                    new: "docs".into(),
                },
                finish_bytes,
            ),
        ] {
            assert_eq!(Progress::completion_room(&event).unwrap(), reserved);
            let legacy = frame(u64::MAX, &serde_json::to_vec(&event).unwrap()).unwrap();
            let plan = FramePlan::new(u64::MAX, &event).unwrap();
            let mut actual = Vec::new();
            plan.write(&mut actual).unwrap();
            assert_eq!(plan.bytes(), legacy.len() as u64);
            assert_eq!(actual, legacy);
        }
    }

    #[test]
    fn failed_multibuffer_append_seals_progress_and_reopens_committed_prefix() {
        assert_failed_append_recovers(512, STREAM_BUFFER * 2 + 71, false);
    }

    #[test]
    fn failed_buffered_append_does_not_retry_flush_and_reopens_committed_prefix() {
        assert_failed_append_recovers(2, FRAME_HEADER + 71, true);
    }

    fn assert_failed_append_recovers(entries: usize, cut: usize, buffered: bool) {
        let fixture = Fixture::new();
        let base = Manifest::default();
        let mut progress = fixture.open(&base);
        let value = entry(b"committed", 20);
        let mut stage = storage::Temporary::new(&fixture.root).unwrap();
        stage
            .file
            .as_mut()
            .unwrap()
            .write_all(b"committed")
            .unwrap();
        progress
            .begin(
                &fixture.root,
                "prior.txt",
                "prior.txt",
                None,
                &value,
                Some(stage.file.as_ref().unwrap().metadata().unwrap()),
            )
            .unwrap();
        stage.publish("prior.txt").unwrap();
        progress.commit().unwrap();
        let prefix = journal_bytes(&fixture);
        let prior = serde_json::to_value(&progress.journal).unwrap();
        let sequence = progress.next_sequence;
        let event = Event::Observe(
            (0..entries)
                .map(|index| {
                    (
                        format!("documents/item-{index:04}.txt"),
                        Observation {
                            before: None,
                            entry: value.clone(),
                        },
                    )
                })
                .collect(),
        );
        let suffix = frame(sequence, &serde_json::to_vec(&event).unwrap()).unwrap();
        if buffered {
            // Cover a frame below the old buffering threshold as well as a
            // larger frame; both must retain exactly the same partial suffix.
            assert!(suffix.len() < STREAM_BUFFER);
            assert!(cut > FRAME_HEADER && cut < suffix.len());
        } else {
            assert!(suffix.len() > cut + STREAM_BUFFER);
        }
        let fault =
            storage::append_write_fault::Failure::start(&fixture.state, &progress.name, cut)
                .unwrap();
        let writes = storage::durability_writes::Recorder::start();
        let failure = progress.append(event).unwrap_err();
        assert!(matches!(&failure, Error::Io(_)));
        assert!(
            failure
                .to_string()
                .contains(storage::append_write_fault::MESSAGE)
        );
        assert_eq!(writes.bytes(), cut as u64);
        drop(writes);
        let (successful_writes, failures) = fault.counts();
        assert!(
            successful_writes >= 1,
            "the partial suffix reached the file"
        );
        assert_eq!(failures, 1, "buffer cleanup must not retry a failed write");
        let partial = journal_bytes(&fixture);
        assert_eq!(partial.len(), prefix.len() + cut);
        assert_eq!(&partial[..prefix.len()], prefix.as_slice());
        assert_eq!(&partial[prefix.len()..], &suffix[..cut]);
        assert!(!progress.append_ready);
        assert_eq!(progress.file_length, prefix.len() as u64);
        assert_eq!(progress.next_sequence, sequence);
        assert_eq!(serde_json::to_value(&progress.journal).unwrap(), prior);
        assert!(
            progress
                .finish(&base)
                .unwrap_err()
                .to_string()
                .contains("reopen")
        );
        assert_eq!(journal_bytes(&fixture), partial);
        assert_eq!(fault.counts(), (successful_writes, 1));
        drop(fault);
        drop(progress);
        let mut reopened = fixture.open(&base);
        assert!(reopened.append_ready);
        assert_eq!(serde_json::to_value(&reopened.journal).unwrap(), prior);
        assert_eq!(
            journal_bytes(&fixture),
            checkpoint(&decode_log(&prefix).unwrap()).unwrap()
        );
        assert_eq!(fixture.root.read("prior.txt").unwrap(), b"committed");
        reopened.append(Event::Observe(BTreeMap::new())).unwrap();
        assert!(reopened.append_ready);
    }

    #[test]
    fn streamed_journal_bytes_match_legacy_frames_and_reopen_checkpoint() {
        let fixture = Fixture::new();
        let base = manifest(entry(b"baseline", 10));
        let mut progress = fixture.open(&base);
        let mut expected = checkpoint(&progress.journal).unwrap();
        let observed = BTreeMap::from([
            (
                "a.txt".into(),
                Observation {
                    before: base.entries.get("a.txt").cloned(),
                    entry: entry(b"changed", 20),
                },
            ),
            (
                "café/notes.txt".into(),
                Observation {
                    before: None,
                    entry: tombstone(30),
                },
            ),
        ]);
        let events = [
            Event::Observe(observed),
            Event::Finish(hash(&manifest(entry(b"later", 40))).unwrap()),
        ];
        let writes = storage::durability_writes::Recorder::start();
        for event in events {
            expected.extend(
                frame(progress.next_sequence, &serde_json::to_vec(&event).unwrap()).unwrap(),
            );
            progress.append(event).unwrap();
            assert_eq!(journal_bytes(&fixture), expected);
        }
        assert_eq!(writes.bytes(), expected.len() as u64);
        drop(writes);
        assert_eq!(
            hash(&base).unwrap(),
            digest(&serde_json::to_vec(&base).unwrap())
        );
        let decoded = decode_log(&expected).unwrap();
        let expected_checkpoint = checkpoint(&decoded).unwrap();
        drop(progress);
        let reopened = fixture.open(&base);
        assert_eq!(journal_bytes(&fixture), expected_checkpoint);
        assert_eq!(
            serde_json::to_value(&reopened.journal).unwrap(),
            serde_json::to_value(decoded).unwrap()
        );
        assert_eq!(reopened.next_sequence, 1);
        assert_eq!(reopened.file_length, expected_checkpoint.len() as u64);
    }

    #[test]
    fn streamed_replay_matches_legacy_at_every_tail_boundary_and_corruption() {
        struct ShortReads<'a> {
            bytes: &'a [u8],
            chunk: usize,
            largest_request: usize,
        }
        impl Read for ShortReads<'_> {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                self.largest_request = self.largest_request.max(output.len());
                let count = output.len().min(self.chunk).min(self.bytes.len());
                output[..count].copy_from_slice(&self.bytes[..count]);
                self.bytes = &self.bytes[count..];
                Ok(count)
            }
        }
        let fixture = Fixture::new();
        let base = Manifest::default();
        let progress = fixture.open(&base);
        let prefix = checkpoint(&progress.journal).unwrap();
        let event = Event::Observe(BTreeMap::from([(
            "note.txt".into(),
            Observation {
                before: None,
                entry: entry(b"note", 20),
            },
        )]));
        let tail = frame(1, &serde_json::to_vec(&event).unwrap()).unwrap();
        let mut cases = Vec::new();
        for length in 0..=tail.len() {
            let mut bytes = prefix.clone();
            bytes.extend_from_slice(&tail[..length]);
            cases.push(bytes);
        }
        for offset in [0, 4, 12, 20, 84, FRAME_HEADER, tail.len() - 1] {
            let mut bad = tail.clone();
            bad[offset] ^= 1;
            let mut bytes = prefix.clone();
            bytes.extend(bad);
            cases.push(bytes);
        }
        // Complete, checksummed JSON EOF is corruption, not a torn file tail.
        let mut bytes = prefix.clone();
        bytes.extend(frame(1, b"{").unwrap());
        cases.push(bytes);
        let mut oversized = tail[..FRAME_HEADER].to_vec();
        oversized[12..20].copy_from_slice(&(MAX_FRAME_BYTES as u64 + 1).to_le_bytes());
        let checksum = digest(&oversized[..84]);
        oversized[84..].copy_from_slice(checksum.as_bytes());
        let mut bytes = prefix.clone();
        bytes.extend(oversized);
        cases.push(bytes);
        for bytes in cases {
            let expected = decode_log(&bytes).map(|journal| serde_json::to_value(journal).unwrap());
            for chunk in [1, 7, STREAM_BUFFER] {
                let mut reader = ShortReads {
                    bytes: &bytes,
                    chunk,
                    largest_request: 0,
                };
                let actual = decode_log_reader(&mut reader, bytes.len() as u64)
                    .map(|journal| serde_json::to_value(journal).unwrap());
                match (&expected, actual) {
                    (Ok(expected), Ok(actual)) => assert_eq!(*expected, actual),
                    (Err(expected), Err(actual)) => {
                        assert_eq!(expected.to_string(), actual.to_string())
                    }
                    (_, actual) => panic!(
                        "legacy/streamed replay differs at {} bytes: {actual:?}",
                        bytes.len()
                    ),
                }
                assert!(reader.largest_request <= MAX_FRAME_BYTES);
            }
        }
        for length in 0..prefix.len() {
            assert!(decode_log_reader(&prefix[..length], length as u64).is_err());
        }
    }

    #[test]
    fn streamed_json_limit_and_failed_write_preserve_existing_file() {
        let escaped = "quoted \"name\"\\line\n café";
        let (length, hash) = json_digest_to(std::io::sink(), &escaped, u64::MAX).unwrap();
        let legacy = serde_json::to_vec(&escaped).unwrap();
        assert_eq!(length, legacy.len() as u64);
        assert_eq!(hex::encode(hash), digest(&legacy));
        let value = "x".repeat(STREAM_BUFFER * 2);
        assert!(json_digest_to(std::io::sink(), &value, 63).is_err());
        let fixture = Fixture::new();
        storage::atomic_write(&fixture.state, "existing", b"previous").unwrap();
        let result = storage::atomic_write_with(&fixture.state, "existing", |writer| {
            writer.write_all(value.as_bytes())?;
            Err(Error::Centeral(
                "injected serialization/write failure".into(),
            ))
        });
        assert!(result.is_err());
        assert_eq!(fixture.state.read("existing").unwrap(), b"previous");
        assert_eq!(fixture.state.entries().unwrap().count(), 1);
    }

    // This workload deliberately uses only APIs present before streaming, so the
    // exact same test body can be applied to the baseline for process RSS/CPU comparison.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "local memory/CPU workload; run one process with R72_HISTORY_FRAMES=1, 4 or 8"]
    fn recovery_history_memory_workload() {
        let frames: usize = std::env::var("R72_HISTORY_FRAMES")
            .unwrap_or_else(|_| "1".into())
            .parse()
            .unwrap();
        assert!([1, 4, 8].contains(&frames));
        let entries: usize = std::env::var("R72_HISTORY_ENTRIES")
            .unwrap_or_else(|_| "16000".into())
            .parse()
            .unwrap();
        assert!([16_000, 32_000, 64_000].contains(&entries));
        let cpu_ticks = || {
            let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
            let fields = stat
                .rsplit_once(") ")
                .unwrap()
                .1
                .split_whitespace()
                .collect::<Vec<_>>();
            fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
        };
        let started = std::time::Instant::now();
        let started_cpu = cpu_ticks();
        let fixture = Fixture::new();
        let base = Manifest::default();
        let value = entry(b"same representative local contents", 20);
        let raw = Manifest {
            entries: (0..entries)
                .map(|index| (format!("documents/item-{index:05}.txt"), value.clone()))
                .collect(),
        };
        let mut local = raw.clone();
        let mut progress = fixture.open(&base);
        for _ in 0..frames {
            progress.observe(&mut local, &raw, &base, "a", 20).unwrap();
        }
        let name = format!("applied-{SET}.json");
        let log_bytes = storage::read_name(&fixture.state, &name)
            .unwrap()
            .metadata()
            .unwrap()
            .len();
        drop(progress);
        drop(local);
        drop(raw);
        let reopen_writes = storage::durability_writes::Recorder::start();
        let reopen_started_cpu = cpu_ticks();
        let reopen_started = std::time::Instant::now();
        let reopened = fixture.open(&base);
        let reopen_elapsed = reopen_started.elapsed();
        let reopen_cpu = cpu_ticks() - reopen_started_cpu;
        let reopen_written_bytes = reopen_writes.bytes();
        drop(reopen_writes);
        assert_eq!(reopened.journal.observations.len(), entries);
        assert!(reopened.journal.applied.is_empty());
        assert!(reopened.journal.pending.is_none());
        assert!(reopened.journal.finishing.is_none());
        for (index, (path, observed)) in reopened.journal.observations.iter().enumerate() {
            assert_eq!(*path, format!("documents/item-{index:05}.txt"));
            assert!(observed.before.is_none());
            assert_eq!(observed.entry, value);
        }
        let checkpoint_bytes = storage::read_name(&fixture.state, &name)
            .unwrap()
            .metadata()
            .unwrap()
            .len();
        assert!(checkpoint_bytes < log_bytes);
        drop(reopened);
        let elapsed = started.elapsed();
        let cpu = cpu_ticks() - started_cpu;
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let high_water = status
            .lines()
            .find(|line| line.starts_with("VmHWM:"))
            .unwrap();
        println!(
            "entries={entries} frames={frames} log_bytes={log_bytes} checkpoint_bytes={checkpoint_bytes} elapsed_ms={} cpu_ticks={cpu} reopen_elapsed_ms={} reopen_cpu_ticks={reopen_cpu} reopen_written_bytes={reopen_written_bytes} {high_water} elapsed_ns={} reopen_elapsed_ns={}",
            elapsed.as_millis(),
            reopen_elapsed.as_millis(),
            elapsed.as_nanos(),
            reopen_elapsed.as_nanos()
        );
    }

    include!("delete_claim_contracts_tests.rs");
    sync_delete_claim_contracts!();
}
