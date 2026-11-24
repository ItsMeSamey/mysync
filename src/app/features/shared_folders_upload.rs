//! Owned outbound new-file upload. Capture actual bounded bytes before consent;
//! retain the same requester on every ordinary completion/error/cancellation.
//! No source reopening, overwrite, automatic replay, acknowledgement or session
//! replacement. Local join is not remote IO settlement.

use cap_std::{ambient_authority, fs::Dir};
use centeral_sdk::file_transfer::TransferDigest;
use centeral_sdk::live_folder_upload::{
    self as wire, Command, Intent, Phase, Receipt, Reply, UploadProfile, UploadRequester,
};
use rustix::fs::{self, FileType, Mode, OFlags};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::watch, task::JoinHandle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceIssue {
    Unsupported,
    TooLarge,
    Changed,
    Stopped,
    Io,
    WorkerFailed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadIssue {
    /// Begin was never dispatched; no remote operation was created by this job.
    NotDispatched,
    Stopped,
    Transport,
    /// The original anonymous snapshot could not be read; remote recovery remains separate.
    SourceIo,
    Invalid,
    RecoveryRequired,
    NotAdmitted {
        operation: u64,
        code: wire::Failure,
    },
    Failed(wire::Failure),
    WorkerFailed,
}

/// This only closes local new-work admission. A blocked filesystem call keeps
/// its original worker and descriptor owned until join actually completes.
#[derive(Clone)]
pub struct UploadStop {
    signal: watch::Sender<bool>,
}
impl UploadStop {
    fn new() -> Self {
        let (signal, _) = watch::channel(false);
        Self { signal }
    }
    pub fn request_stop(&self) {
        self.signal.send_replace(true);
    }
    pub fn requested(&self) -> bool {
        *self.signal.borrow()
    }
}

const CAPTURE_BUFFER_BYTES: usize = 64 * 1024;

/// Issued only after the original locked actor ledger has durably recorded,
/// created, unlinked and directory-synced its private empty stage and retired
/// that creation intent. This type cannot create or reopen a filesystem path.
pub struct SourceStage {
    file: File,
}
impl SourceStage {
    pub fn from_anonymous(mut file: File) -> Result<Self, SourceIssue> {
        let stat = fs::fstat(&file).map_err(|_| SourceIssue::Io)?;
        let flags = fs::fcntl_getfl(&file).map_err(|_| SourceIssue::Io)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_nlink != 0
            || stat.st_size != 0
            || flags & OFlags::ACCMODE != OFlags::RDWR
            || flags.contains(OFlags::APPEND)
            || file.stream_position().map_err(|_| SourceIssue::Io)? != 0
        {
            return Err(SourceIssue::Unsupported);
        }
        Ok(Self { file })
    }
}

/// Private immutable disk snapshot. Only these owned workers access its exact
/// anonymous descriptor; no pathname is retained or reopened after capture.
/// This is the captured byte sequence, not an atomic source-file snapshot.
pub struct CapturedSource {
    file: Arc<Mutex<File>>,
    size: u64,
    sha256: String,
    profile: UploadProfile,
}
impl CapturedSource {
    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
    pub fn profile(&self) -> &UploadProfile {
        &self.profile
    }
    pub fn intent(&self, parent: String, name: String) -> Result<Intent, UploadIssue> {
        let intent = Intent {
            parent,
            name,
            size: self.size(),
            sha256: self.sha256.clone(),
        };
        intent
            .validate_for(&self.profile)
            .map_err(|_| UploadIssue::Invalid)?;
        Ok(intent)
    }
    async fn read_chunk(
        &self,
        offset: u64,
        max_bytes: usize,
        stop: UploadStop,
    ) -> Result<Vec<u8>, UploadIssue> {
        let file = Arc::clone(&self.file);
        let size = self.size;
        let max_chunk_bytes = self.profile.limits().max_chunk_bytes as usize;
        // The outer owned upload task awaits this exact blocking job, including
        // during Stop. Timeout of its caller's join never detaches this read.
        tokio::task::spawn_blocking(move || {
            if stop.requested() {
                return Err(UploadIssue::Stopped);
            }
            if offset > size || max_bytes == 0 || max_bytes > max_chunk_bytes {
                return Err(UploadIssue::Invalid);
            }
            let mut file = file.lock().map_err(|_| UploadIssue::WorkerFailed)?;
            if file.stream_position().map_err(|_| UploadIssue::SourceIo)? != offset {
                return Err(UploadIssue::Invalid);
            }
            let count = (size - offset).min(max_bytes as u64) as usize;
            let mut bytes = vec![0; count];
            file.read_exact(&mut bytes)
                .map_err(|_| UploadIssue::SourceIo)?;
            if offset + count as u64 == size {
                let mut eof = [0; 1];
                if file.read(&mut eof).map_err(|_| UploadIssue::SourceIo)? != 0 {
                    return Err(UploadIssue::Invalid);
                }
            }
            if stop.requested() {
                return Err(UploadIssue::Stopped);
            }
            Ok(bytes)
        })
        .await
        .map_err(|_| UploadIssue::WorkerFailed)?
    }
}

pub struct SourceWorker {
    worker: Option<JoinHandle<Result<CapturedSource, SourceIssue>>>,
    stop: UploadStop,
}
impl SourceWorker {
    /// `selected` must come from the original correlated user file selection.
    /// It is consumed once, locally, and never appears in a remote request.
    pub fn start(
        selected: PathBuf,
        stage: SourceStage,
        profile: UploadProfile,
        max_bytes: u64,
    ) -> Self {
        Self::spawn(move |stop| {
            if stop.requested() {
                return Err(SourceIssue::Stopped);
            }
            profile.validate().map_err(|_| SourceIssue::Unsupported)?;
            let max_bytes = max_bytes.min(profile.limits().max_file_bytes);
            if max_bytes == 0 {
                return Err(SourceIssue::TooLarge);
            }
            let mut file = open_source(&selected)?;
            capture(&mut file, stage.file, profile, max_bytes, &stop)
        })
    }
    fn spawn(
        work: impl FnOnce(UploadStop) -> Result<CapturedSource, SourceIssue> + Send + 'static,
    ) -> Self {
        let stop = UploadStop::new();
        let signal = stop.clone();
        Self {
            worker: Some(tokio::task::spawn_blocking(move || work(signal))),
            stop,
        }
    }
    pub fn stop_handle(&self) -> UploadStop {
        self.stop.clone()
    }
    /// Timeout/cancel of this wait keeps the exact JoinHandle in this owner.
    pub async fn join(
        &mut self,
        wait: Duration,
    ) -> Result<Option<Result<CapturedSource, SourceIssue>>, SourceIssue> {
        let worker = self.worker.as_mut().ok_or(SourceIssue::WorkerFailed)?;
        match tokio::time::timeout(wait, worker).await {
            Err(_) => Ok(None),
            Ok(result) => {
                self.worker.take();
                result.map(Some).map_err(|_| SourceIssue::WorkerFailed)
            }
        }
    }
}
impl Drop for SourceWorker {
    fn drop(&mut self) {
        self.stop.request_stop();
    }
}

fn open_source(selected: &Path) -> Result<File, SourceIssue> {
    let parent = selected
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or(SourceIssue::Unsupported)?;
    let name = selected.file_name().ok_or(SourceIssue::Unsupported)?;
    let directory =
        Dir::open_ambient_dir(parent, ambient_authority()).map_err(|_| SourceIssue::Io)?;
    let descriptor = fs::openat(
        &directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        if error == rustix::io::Errno::LOOP {
            SourceIssue::Unsupported
        } else {
            SourceIssue::Io
        }
    })?;
    let file = File::from(descriptor);
    source_stamp(&file)?; // A FIFO/device/socket is rejected before any read.
    Ok(file)
}
#[derive(PartialEq, Eq)]
struct SourceStamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i128, i128),
    changed: (i128, i128),
}
fn source_stamp(file: &File) -> Result<SourceStamp, SourceIssue> {
    let stat = fs::fstat(file).map_err(|_| SourceIssue::Io)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_size < 0 {
        return Err(SourceIssue::Unsupported);
    }
    Ok(SourceStamp {
        device: stat.st_dev,
        inode: stat.st_ino,
        size: stat.st_size as u64,
        modified: (stat.st_mtime as i128, stat.st_mtime_nsec as i128),
        changed: (stat.st_ctime as i128, stat.st_ctime_nsec as i128),
    })
}
fn capture(
    file: &mut File,
    mut stage: File,
    profile: UploadProfile,
    max_bytes: u64,
    stop: &UploadStop,
) -> Result<CapturedSource, SourceIssue> {
    if stop.requested() {
        return Err(SourceIssue::Stopped);
    }
    let before = source_stamp(file)?;
    if before.size > max_bytes {
        return Err(SourceIssue::TooLarge);
    }
    let (size, sha256) = read_captured(file, before, max_bytes, stop, &mut stage)?;
    // Surface deferred write errors before showing the confirmation. The file
    // is anonymous; crash recovery never reopens or resumes this snapshot.
    stage.sync_data().map_err(|_| SourceIssue::Io)?;
    stage
        .seek(SeekFrom::Start(0))
        .map_err(|_| SourceIssue::Io)?;
    if stop.requested() {
        return Err(SourceIssue::Stopped);
    }
    Ok(CapturedSource {
        file: Arc::new(Mutex::new(stage)),
        size,
        sha256,
        profile,
    })
}
fn read_captured(
    file: &mut File,
    before: SourceStamp,
    max_bytes: u64,
    stop: &UploadStop,
    stage: &mut File,
) -> Result<(u64, String), SourceIssue> {
    let mut digest = TransferDigest::default();
    let mut buffer = [0u8; CAPTURE_BUFFER_BYTES];
    loop {
        if stop.requested() {
            return Err(SourceIssue::Stopped);
        }
        let count = match file.read(&mut buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            value => value.map_err(|_| SourceIssue::Io)?,
        };
        if stop.requested() {
            return Err(SourceIssue::Stopped);
        }
        if count == 0 {
            break;
        }
        if digest
            .bytes()
            .checked_add(count as u64)
            .is_none_or(|size| size > max_bytes)
        {
            return Err(SourceIssue::TooLarge);
        }
        stage
            .write_all(&buffer[..count])
            .map_err(|_| SourceIssue::Io)?;
        digest
            .update(&buffer[..count])
            .map_err(|_| SourceIssue::TooLarge)?;
    }
    if source_stamp(file)? != before || digest.bytes() != before.size {
        return Err(SourceIssue::Changed);
    }
    Ok((digest.bytes(), digest.sha256()))
}

/// Only actual joined completion returns the requester. The caller retains this
/// owner through timeout/shutdown and records any JoinError as unresolved debt.
/// The write-ahead operation/intent must already be durable before start().
pub struct UploadWorker {
    worker: Option<JoinHandle<UploadOutcome>>,
    stop: UploadStop,
    progress: watch::Receiver<Option<Receipt>>,
}
#[derive(Default)]
struct TransferTiming {
    begin_request_started: Option<Instant>,
    acknowledged_chunks: u64,
    acknowledged_bytes: u64,
    matching_commit_ns: Option<u64>,
}
impl TransferTiming {
    fn report(&self, plan: &UploadPlan, result: &Result<Receipt, UploadIssue>) {
        // Timing is diagnostic only. It cannot acknowledge, persist, resume or
        // retire an operation, and never includes source names or identities.
        let complete = self.matching_commit_ns.is_some()
            && self.acknowledged_bytes == plan.intent.size
            && result.as_ref().is_ok_and(|receipt| {
                receipt.phase == Phase::Committed
                    && receipt.operation == plan.operation
                    && receipt.intent == plan.intent
                    && receipt.bytes == plan.intent.size
                    && receipt.sha256 == plan.intent.sha256
            });
        let sample = serde_json::json!({
            "schema": 1,
            "metric": "local_begin_request_start_to_matching_committed_receipt",
            "profile": if plan.source.profile().is_legacy() { "legacy_v1" } else { "stream_v2" },
            "chunk_bytes": plan.max_chunk_bytes,
            "expected_bytes": plan.intent.size,
            "acknowledged_bytes": self.acknowledged_bytes,
            "acknowledged_chunks": self.acknowledged_chunks,
            "complete": complete,
            "integrity_verified": complete,
            "elapsed_ns": if complete { self.matching_commit_ns } else { None },
            "attempt_elapsed_ns": self.begin_request_started.and_then(|start| u64::try_from(start.elapsed().as_nanos()).ok()),
            "begin_request_started": self.begin_request_started.is_some(),
            "cleanup_included": false,
        });
        tracing::info!(code = "shared_folder_upload_transfer_measurement", sample = %sample,
            "Owned file addition transfer observation; cleanup is separate");
    }
}
struct UploadPlan {
    source: CapturedSource,
    intent: Intent,
    operation: u64,
    max_chunk_bytes: u32,
    deadline: Duration,
    stop: UploadStop,
    progress: watch::Sender<Option<Receipt>>,
}
pub struct UploadOutcome {
    pub requester: UploadRequester,
    pub operation: u64,
    pub intent: Intent,
    pub result: Result<Receipt, UploadIssue>,
    /// Last actual validated receipt, including Receiving/RecoveryRequired.
    /// It is not upgraded to terminal merely because the local job joined.
    pub last_receipt: Option<Receipt>,
}
impl UploadWorker {
    pub fn start(
        mut requester: UploadRequester,
        source: CapturedSource,
        intent: Intent,
        expected_operation: u64,
        max_chunk_bytes: u32,
        deadline: Duration,
    ) -> Self {
        let stop = UploadStop::new();
        let (progress_sender, progress) = watch::channel(None);
        let plan = UploadPlan {
            source,
            intent,
            operation: expected_operation,
            max_chunk_bytes,
            deadline,
            stop: stop.clone(),
            progress: progress_sender,
        };
        let worker = tokio::spawn(async move {
            let mut last_receipt = None;
            let mut timing = TransferTiming::default();
            let result = transfer(&mut requester, &plan, &mut last_receipt, &mut timing).await;
            timing.report(&plan, &result);
            UploadOutcome {
                requester,
                operation: expected_operation,
                intent: plan.intent,
                result,
                last_receipt,
            }
        });
        Self {
            worker: Some(worker),
            stop,
            progress,
        }
    }
    pub fn stop_handle(&self) -> UploadStop {
        self.stop.clone()
    }
    /// Last actual validated remote receipt; never bytes merely queued locally.
    pub fn progress(&self) -> Option<Receipt> {
        self.progress.borrow().clone()
    }
    pub async fn join(&mut self, wait: Duration) -> Result<Option<UploadOutcome>, UploadIssue> {
        let worker = self.worker.as_mut().ok_or(UploadIssue::WorkerFailed)?;
        match tokio::time::timeout(wait, worker).await {
            Err(_) => Ok(None),
            Ok(result) => {
                self.worker.take();
                result.map(Some).map_err(|_| UploadIssue::WorkerFailed)
            }
        }
    }
}
impl Drop for UploadWorker {
    fn drop(&mut self) {
        self.stop.request_stop();
    }
}

async fn request(
    requester: &mut UploadRequester,
    command: Command,
    plan: &UploadPlan,
    last: &mut Option<Receipt>,
    timing: &mut TransferTiming,
) -> Result<Receipt, UploadIssue> {
    if plan.stop.requested() {
        return Err(UploadIssue::Stopped);
    }
    // Once admitted, retain this exact SDK call until its reply/error/deadline.
    // Stop prevents the next mutation; independent original-session Close may
    // interrupt this wait, but never substitutes for observing its completion.
    if matches!(&command, Command::Begin { .. }) {
        timing.begin_request_started = Some(Instant::now());
    }
    #[cfg(test)]
    let chunk_observation = match &command {
        Command::Chunk { operation, offset, bytes } if tracing::enabled!(target: "centeral::upload_attribution", tracing::Level::INFO) => requester.next_request_id().ok().map(|request| {
            let key = serde_json::json!({
                "session": hex::encode(<sha2::Sha256 as sha2::Digest>::digest(requester.context().session.id.as_bytes())),
                "operation": operation, "request": request, "offset": offset, "bytes": bytes.len(),
                "layer": "sdk", "edge": "start", "elapsed_ns": null, "ok": null,
            });
            tracing::info!(target: "centeral::upload_attribution", code = "upload_chunk_attribution", sample = %key);
            (key, Instant::now())
        }),
        _ => None,
    };
    #[cfg(not(test))]
    let response = requester
        .request(command, plan.deadline)
        .await
        .map_err(|_| UploadIssue::Transport)?;
    #[cfg(test)]
    let response = requester.request(command, plan.deadline).await;
    #[cfg(test)]
    if let Some((mut key, started)) = chunk_observation {
        let elapsed = u64::try_from(started.elapsed().as_nanos()).ok();
        key["edge"] = serde_json::json!("finish");
        key["elapsed_ns"] = serde_json::json!(elapsed);
        key["ok"] = serde_json::json!(response.as_ref().is_ok_and(
            |response| matches!(&response.reply,
            Reply::State { receipt } if receipt.phase == Phase::Receiving
                && receipt.bytes == key["offset"].as_u64().unwrap_or(u64::MAX)
                    .saturating_add(key["bytes"].as_u64().unwrap_or(u64::MAX)))
        ));
        tracing::info!(target: "centeral::upload_attribution", code = "upload_chunk_attribution", sample = %key);
    }
    #[cfg(test)]
    let response = response.map_err(|_| UploadIssue::Transport)?;
    match response.reply {
        Reply::State { receipt } => {
            *last = Some(receipt.clone());
            let _ = plan.progress.send_replace(Some(receipt.clone()));
            if receipt.phase == Phase::RecoveryRequired {
                Err(UploadIssue::RecoveryRequired)
            } else {
                Ok(receipt)
            }
        }
        Reply::NotAdmitted { operation, code } => Err(UploadIssue::NotAdmitted { operation, code }),
        Reply::Failed { code } => Err(UploadIssue::Failed(code)),
        _ => Err(UploadIssue::Invalid),
    }
}
async fn transfer(
    requester: &mut UploadRequester,
    plan: &UploadPlan,
    last: &mut Option<Receipt>,
    timing: &mut TransferTiming,
) -> Result<Receipt, UploadIssue> {
    let operation = plan.operation;
    // Existing uncertainty belongs to an earlier operation, never a new no-IO
    // receipt. Return the original requester without replacing that obligation.
    if requester.uncertain_operation().is_some() {
        return Err(UploadIssue::Invalid);
    }
    if requester.next_request_id().ok() != Some(operation)
        || operation == 0
        || plan.max_chunk_bytes != requester.profile().limits().max_chunk_bytes
        || plan.deadline.is_zero()
        || plan.source.size() != plan.intent.size
        || plan.source.sha256() != plan.intent.sha256
        || plan.source.profile() != requester.profile()
        || plan.intent.validate_for(requester.profile()).is_err()
    {
        return Err(UploadIssue::NotDispatched);
    }
    let first = request(
        requester,
        Command::Begin {
            intent: plan.intent.clone(),
        },
        plan,
        last,
        timing,
    )
    .await;
    if first.is_err()
        && requester.next_request_id().ok() == Some(operation)
        && requester.uncertain_operation().is_none()
    {
        return Err(UploadIssue::NotDispatched);
    }
    let first = first?;
    if first.terminal() {
        return Ok(first);
    }
    if first.phase != Phase::Receiving || first.bytes != 0 {
        return Err(UploadIssue::Invalid);
    }
    let chunk_size = plan.max_chunk_bytes as usize;
    let mut offset = 0u64;
    loop {
        let chunk = plan
            .source
            .read_chunk(offset, chunk_size, plan.stop.clone())
            .await?;
        if chunk.is_empty() {
            break;
        }
        let count = chunk.len() as u64;
        let receipt = request(
            requester,
            Command::Chunk {
                operation,
                offset,
                bytes: chunk,
            },
            plan,
            last,
            timing,
        )
        .await?;
        if receipt.terminal() {
            return Ok(receipt);
        }
        offset += count;
        if receipt.phase != Phase::Receiving || receipt.bytes != offset {
            return Err(UploadIssue::Invalid);
        }
        timing.acknowledged_chunks += 1;
        timing.acknowledged_bytes = offset;
        if offset == plan.source.size() {
            break;
        }
    }
    let receipt = request(requester, Command::Commit { operation }, plan, last, timing).await?;
    if !receipt.terminal() {
        return Err(UploadIssue::Invalid);
    }
    if receipt.phase == Phase::Committed
        && receipt.operation == operation
        && receipt.intent == plan.intent
        && receipt.bytes == plan.intent.size
        && receipt.sha256 == plan.intent.sha256
    {
        timing.matching_commit_ns = timing
            .begin_request_started
            .and_then(|start| u64::try_from(start.elapsed().as_nanos()).ok());
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{OpenOptionsExt, symlink};

    fn stage(directory: &Path) -> SourceStage {
        // Test-only owned directory models the actor's successful detach. The
        // actor integration separately tests its durable creation-intent ordering.
        let path = directory.join("private-stage");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        File::open(directory).unwrap().sync_all().unwrap();
        SourceStage::from_anonymous(file).unwrap()
    }

    #[tokio::test]
    async fn captured_regular_source_keeps_exact_bytes_after_source_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("source.bin");
        let size = wire::MAX_FILE_BYTES + 8193;
        let mut original = File::create(&selected).unwrap();
        let buffer = [173; CAPTURE_BUFFER_BYTES];
        let mut expected = TransferDigest::default();
        let mut left = size;
        while left != 0 {
            let count = left.min(buffer.len() as u64) as usize;
            original.write_all(&buffer[..count]).unwrap();
            expected.update(&buffer[..count]).unwrap();
            left -= count as u64;
        }
        drop(original);
        // Explicit v2 opt-in is required; a larger live limit cannot widen v1.
        let mut legacy = SourceWorker::start(
            selected.clone(),
            stage(directory.path()),
            UploadProfile::LegacyV1,
            size,
        );
        assert!(matches!(
            legacy.join(Duration::from_secs(2)).await.unwrap().unwrap(),
            Err(SourceIssue::TooLarge)
        ));
        let profile = UploadProfile::streaming_with_chunk_bytes(wire::STREAM_CHUNK_BYTES).unwrap();
        let mut worker = SourceWorker::start(
            selected.clone(),
            stage(directory.path()),
            profile,
            profile.limits().max_file_bytes,
        );
        let captured = worker
            .join(Duration::from_secs(2))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        std::fs::remove_file(&selected).unwrap();
        std::fs::write(&selected, b"replacement").unwrap();
        assert_eq!(captured.sha256(), expected.sha256());
        assert_eq!(captured.size(), size);
        assert_eq!(captured.profile(), &profile);
        assert_eq!(
            fs::fstat(&*captured.file.lock().unwrap()).unwrap().st_nlink,
            0
        );
        let intent = captured
            .intent("root".into(), "New file.bin".into())
            .unwrap();
        assert_eq!(intent.size, size);
        assert!(intent.validate().is_err());
        intent.validate_for(&profile).unwrap();
        let mut sent = TransferDigest::default();
        loop {
            let bytes = captured
                .read_chunk(
                    sent.bytes(),
                    profile.limits().max_chunk_bytes as usize,
                    UploadStop::new(),
                )
                .await
                .unwrap();
            assert!(bytes.len() <= profile.limits().max_chunk_bytes as usize);
            if bytes.is_empty() {
                break;
            }
            assert!(bytes.iter().all(|byte| *byte == 173));
            sent.update(&bytes).unwrap();
        }
        assert_eq!(sent.bytes(), size);
        assert_eq!(sent.sha256(), expected.sha256());
    }
    #[tokio::test]
    async fn unsupported_source_and_live_size_bound_fail_before_capture() {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("source.bin");
        std::fs::write(&selected, b"12345").unwrap();
        let link = directory.path().join("link");
        symlink(&selected, &link).unwrap();
        let fifo = directory.path().join("fifo");
        fs::mkfifoat(rustix::fs::CWD, &fifo, Mode::RUSR | Mode::WUSR).unwrap();
        for path in [link, fifo, directory.path().to_path_buf()] {
            let mut worker = SourceWorker::start(
                path,
                stage(directory.path()),
                UploadProfile::LegacyV1,
                wire::MAX_FILE_BYTES,
            );
            assert!(matches!(
                worker.join(Duration::from_secs(2)).await.unwrap().unwrap(),
                Err(SourceIssue::Unsupported)
            ));
        }
        let mut held = open_source(&selected).unwrap();
        let before = source_stamp(&held).unwrap();
        std::fs::write(&selected, b"source grew past the live bound").unwrap();
        assert!(matches!(
            read_captured(
                &mut held,
                before,
                8,
                &UploadStop::new(),
                &mut stage(directory.path()).file
            ),
            Err(SourceIssue::TooLarge)
        ));
        let mut worker = SourceWorker::start(
            selected.clone(),
            stage(directory.path()),
            UploadProfile::LegacyV1,
            4,
        );
        assert!(matches!(
            worker.join(Duration::from_secs(2)).await.unwrap().unwrap(),
            Err(SourceIssue::TooLarge)
        ));

        std::fs::write(&selected, b"12345").unwrap();
        let mut held = open_source(&selected).unwrap();
        let before = source_stamp(&held).unwrap();
        std::fs::write(&selected, b"123456").unwrap();
        assert!(matches!(
            read_captured(
                &mut held,
                before,
                8,
                &UploadStop::new(),
                &mut stage(directory.path()).file
            ),
            Err(SourceIssue::Changed)
        ));

        // Actual OS write rejection, not ENOSPC/native quota acceptance. The
        // public stage constructor rejects the descriptor before source access.
        let path = directory.path().join("readonly-stage");
        std::fs::write(&path, []).unwrap();
        let mut readonly = File::open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(matches!(
            SourceStage::from_anonymous(readonly.try_clone().unwrap()),
            Err(SourceIssue::Unsupported)
        ));
        let mut held = open_source(&selected).unwrap();
        let before = source_stamp(&held).unwrap();
        assert!(matches!(
            read_captured(&mut held, before, 8, &UploadStop::new(), &mut readonly),
            Err(SourceIssue::Io)
        ));
        // A named or nonempty descriptor cannot enter the stage capability.
        let named = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&selected)
            .unwrap();
        assert!(matches!(
            SourceStage::from_anonymous(named),
            Err(SourceIssue::Unsupported)
        ));
        let mut nonempty = stage(directory.path()).file;
        nonempty.write_all(b"x").unwrap();
        nonempty.seek(SeekFrom::Start(0)).unwrap();
        assert!(matches!(
            SourceStage::from_anonymous(nonempty),
            Err(SourceIssue::Unsupported)
        ));
    }
    #[tokio::test]
    async fn stop_retains_actual_open_source_worker_until_join() {
        let directory = tempfile::tempdir().unwrap();
        let selected = directory.path().join("source.bin");
        std::fs::write(&selected, b"original bytes").unwrap();
        let snapshot = stage(directory.path());
        let (entered, observed) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let mut worker = SourceWorker::spawn(move |stop| {
            let mut file = open_source(&selected)?;
            assert_eq!(fs::fstat(&snapshot.file).unwrap().st_nlink, 0);
            let _ = entered.send(());
            held.recv().map_err(|_| SourceIssue::Io)?;
            capture(
                &mut file,
                snapshot.file,
                UploadProfile::LegacyV1,
                wire::MAX_FILE_BYTES,
                &stop,
            )
        });
        observed.await.unwrap();
        worker.stop_handle().request_stop();
        let pending = worker.join(Duration::from_millis(1)).await;
        release.send(()).unwrap();
        assert!(pending.unwrap().is_none());
        assert!(matches!(
            worker.join(Duration::from_secs(2)).await.unwrap().unwrap(),
            Err(SourceIssue::Stopped)
        ));
        assert!(
            worker.worker.is_none(),
            "only actual join retires the retained source/stage owner"
        );
    }
}
