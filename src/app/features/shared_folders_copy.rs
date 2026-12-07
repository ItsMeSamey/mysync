//! Linux Save-copy storage under an explicitly selected retained directory.
//! No ambient remote paths, overwrite, automatic resume, or Sync attachment.
//! This private slice keeps uncertain journals/data for exact-owner recovery.

use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, DirBuilder, DirBuilderExt, OpenOptions, OpenOptionsExt};
use centeral_sdk::file_transfer::{TransferDigest, validate_file_name};
use centeral_sdk::live_folder::{self as wire, FolderReadResult};
use centeral_sdk::live_folder_request::{
    CopyComplete, CopyDescriptor, FolderRequester, RequestContext, RequestOperation, RequestStop,
};
use centeralsync_core::RootProof;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

const OPEN: u8 = 0;
const COMMITTING: u8 = 1;
const STOPPED: u8 = 2;
const COMMITTED: u8 = 3;
const RECOVERY: u8 = 4;
const JOURNAL_LIMIT: usize = 32 * 1024;
const DATA: &str = "payload.partial";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyIdentity {
    pub context: RequestContext,
    pub descriptor: CopyDescriptor,
    /// Locally generated operation ID; never a remote filename.
    pub operation: String,
}
impl CopyIdentity {
    fn validate(&self) -> Result<(), String> {
        self.context.validate().map_err(fixed)?;
        self.descriptor.validate().map_err(fixed)?;
        wire::validate_id(&self.operation).map_err(fixed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestinationReceipt {
    pub identity: CopyIdentity,
    pub directory_device: u64,
    pub directory_inode: u64,
    pub selected_name: String,
    pub bytes: u64,
    pub sha256: String,
    /// Durable destination commit says nothing about remote worker/session join.
    pub remote_cleanup_observed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum StoragePhase {
    Receiving,
    Verified,
    CommitIntent,
    Committed,
    Cancelled,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u16,
    identity: CopyIdentity,
    directory_device: u64,
    directory_inode: u64,
    selected_name: String,
    bytes: u64,
    sha256: String,
    phase: StoragePhase,
    partial_removed: bool,
}

/// Independent local admission fence. Stop cannot interrupt a kernel filesystem
/// call or revoke a commit whose CAS already won. The original owner stays joined
/// explicitly; a concurrent Stop never changes a committed receipt into Cancelled.
#[derive(Clone)]
pub struct CopyStop {
    requested: Arc<AtomicBool>,
    phase: Arc<AtomicU8>,
    wake: Arc<Mutex<Option<mpsc::Sender<StorageCommand>>>>,
}
impl CopyStop {
    fn wake_sender(&self) -> MutexGuard<'_, Option<mpsc::Sender<StorageCommand>>> {
        // The slot holds only a sender. The admission fence and destination
        // recovery state are independent of this lock.
        self.wake.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn stop(&self) {
        self.requested.store(true, Ordering::Release);
        let _ = self
            .phase
            .compare_exchange(OPEN, STOPPED, Ordering::AcqRel, Ordering::Acquire);
        if let Some(sender) = self.wake_sender().as_ref() {
            let _ = sender.try_send(StorageCommand::Stop);
        }
    }
    pub fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }
    pub fn commit_may_have_started(&self) -> bool {
        matches!(
            self.phase.load(Ordering::Acquire),
            COMMITTING | COMMITTED | RECOVERY
        )
    }
}

/// All mutation stays relative to the original directory capabilities. The
/// caller must supply RootProof from the ordinary reviewed destination selection.
/// RootProof observes rename/change; it is not a lock against same-user actors.
pub struct CopyDestination {
    root: Dir,
    proof: RootProof,
    stage: Dir,
    partial: cap_std::fs::File,
    partial_identity: (u64, u64),
    journal: Journal,
    digest: TransferDigest,
    stop: CopyStop,
    uncertain: bool,
}
impl CopyDestination {
    pub fn create(
        root: Dir,
        proof: RootProof,
        identity: CopyIdentity,
        selected_name: String,
    ) -> Result<Self, String> {
        identity.validate()?;
        if !validate_file_name(&selected_name) {
            return Err("Choose a valid destination filename".into());
        }
        proof.verify_current().map_err(fixed)?;
        let meta = root.dir_metadata().map_err(fixed)?;
        let expected = proof.snapshot().identity();
        if (meta.dev(), meta.ino()) != (expected.device(), expected.inode()) {
            return Err("Destination selection changed".into());
        }
        let stage_name = format!(".centeral-folder-copy-{}", identity.operation);
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        root.create_dir_with(&stage_name, &builder).map_err(fixed)?;
        sync_dir(&root)?;
        let stage = root.open_dir_nofollow(&stage_name).map_err(fixed)?;
        let partial = create_file(&stage, DATA)?;
        let partial_meta = partial.metadata().map_err(fixed)?;
        partial.sync_all().map_err(fixed)?;
        let digest = TransferDigest::default();
        let journal = Journal {
            version: 1,
            identity,
            directory_device: meta.dev(),
            directory_inode: meta.ino(),
            selected_name,
            bytes: 0,
            sha256: digest.sha256(),
            phase: StoragePhase::Receiving,
            partial_removed: false,
        };
        let stop = CopyStop {
            requested: Arc::new(AtomicBool::new(false)),
            phase: Arc::new(AtomicU8::new(OPEN)),
            wake: Arc::new(Mutex::new(None)),
        };
        let owner = Self {
            root,
            proof,
            stage,
            partial,
            partial_identity: (partial_meta.dev(), partial_meta.ino()),
            journal,
            digest,
            stop,
            uncertain: false,
        };
        owner.persist()?;
        Ok(owner)
    }
    pub fn stop_handle(&self) -> CopyStop {
        self.stop.clone()
    }
    pub fn bytes(&self) -> u64 {
        self.digest.bytes()
    }
    pub fn identity(&self) -> &CopyIdentity {
        &self.journal.identity
    }
    fn check(&self, identity: &CopyIdentity) -> Result<(), String> {
        if identity != &self.journal.identity || self.uncertain {
            return Err("Original copy identity or storage outcome is uncertain".into());
        }
        if self.stop.requested() {
            return Err("Copy stopped; original cleanup remains owned".into());
        }
        self.proof.verify_current().map_err(fixed)?;
        self.check_partial()
    }
    fn check_partial(&self) -> Result<(), String> {
        let meta = self.stage.symlink_metadata(DATA).map_err(fixed)?;
        let held = self.partial.metadata().map_err(fixed)?;
        if !meta.is_file()
            || (meta.dev(), meta.ino()) != self.partial_identity
            || (held.dev(), held.ino()) != self.partial_identity
            || held.len() != self.digest.bytes()
        {
            return Err("Original copy staging file changed".into());
        }
        Ok(())
    }
    /// Durable local offset, not a host acknowledgment or destination commit.
    pub fn write_chunk(
        &mut self,
        identity: &CopyIdentity,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, String> {
        self.check(identity)?;
        let next = offset
            .checked_add(bytes.len() as u64)
            .ok_or("Copy length overflow")?;
        if self.journal.phase != StoragePhase::Receiving
            || offset != self.digest.bytes()
            || bytes.is_empty()
            || bytes.len() > wire::MAX_CHUNK_BYTES
            || next > identity.descriptor.size
        {
            return Err("Copy chunk does not match original offset and size".into());
        }
        self.uncertain = true;
        self.partial.write_all(bytes).map_err(fixed)?;
        self.partial.sync_all().map_err(fixed)?;
        self.digest.update(bytes).map_err(fixed)?;
        self.journal.bytes = self.digest.bytes();
        self.journal.sha256 = self.digest.sha256();
        self.persist()?;
        self.uncertain = false;
        Ok(next)
    }
    pub fn verify(
        &mut self,
        identity: &CopyIdentity,
        completion: &CopyComplete,
    ) -> Result<(), String> {
        self.check(identity)?;
        if self.journal.phase != StoragePhase::Receiving
            || !completion.matches(&identity.descriptor)
            || completion.size != self.digest.bytes()
            || completion.sha256 != self.digest.sha256()
        {
            return Err("Copy is incomplete or the source digest/version changed".into());
        }
        self.journal.phase = StoragePhase::Verified;
        self.uncertain = true;
        self.persist()?;
        self.uncertain = false;
        Ok(())
    }
    pub fn commit(&mut self, identity: &CopyIdentity) -> Result<DestinationReceipt, String> {
        self.check(identity)?;
        if self.journal.phase != StoragePhase::Verified {
            return Err("Copy has no verified source completion".into());
        }
        self.stop
            .phase
            .compare_exchange(OPEN, COMMITTING, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "Copy was stopped before destination commit")?;
        self.uncertain = true;
        self.journal.phase = StoragePhase::CommitIntent;
        if let Err(error) = self.persist().and_then(|()| {
            self.proof.verify_current().map_err(fixed)?;
            self.check_partial()?;
            self.stage
                .hard_link(DATA, &self.root, &self.journal.selected_name)
                .map_err(fixed)?;
            sync_dir(&self.root)?;
            self.proof.verify_current().map_err(fixed)?;
            Ok(())
        }) {
            self.stop.phase.store(RECOVERY, Ordering::Release);
            return Err(error);
        }
        self.journal.phase = StoragePhase::Committed;
        if let Err(error) = self.persist() {
            self.stop.phase.store(RECOVERY, Ordering::Release);
            return Err(error);
        }
        self.stop.phase.store(COMMITTED, Ordering::Release);
        self.uncertain = false;
        // Retain journal + original staging hard link. Cleanup is an explicit
        // later exact-owner action; a receipt never means those were deleted.
        Ok(DestinationReceipt {
            identity: identity.clone(),
            directory_device: self.journal.directory_device,
            directory_inode: self.journal.directory_inode,
            selected_name: self.journal.selected_name.clone(),
            bytes: self.digest.bytes(),
            sha256: self.digest.sha256(),
            remote_cleanup_observed: false,
        })
    }
    pub fn cancel(&mut self) -> Result<(), String> {
        self.stop.stop();
        if self.stop.commit_may_have_started() || self.uncertain {
            return Err(
                "Original commit/storage outcome requires recovery; retain its files".into(),
            );
        }
        self.journal.phase = StoragePhase::Cancelled;
        self.uncertain = true;
        self.persist()?;
        self.uncertain = false;
        Ok(())
    }
    /// Called only on the returned destination owner after actual worker join.
    /// Removes our one private staging link, retains the durable journal, and
    /// never removes/replaces the chosen destination or another operation.
    pub fn cleanup_owned_partial(&mut self) -> Result<(), String> {
        if self.uncertain
            || !matches!(
                self.journal.phase,
                StoragePhase::Committed | StoragePhase::Cancelled
            )
        {
            return Err("Original copy is not settled for partial cleanup".into());
        }
        if self.journal.partial_removed {
            return Ok(());
        }
        self.check_partial()?;
        if self.journal.phase == StoragePhase::Committed {
            let destination = self
                .root
                .symlink_metadata(&self.journal.selected_name)
                .map_err(fixed)?;
            if !destination.is_file()
                || (destination.dev(), destination.ino()) != self.partial_identity
            {
                return Err(
                    "Committed destination identity changed; retain staging evidence".into(),
                );
            }
        }
        self.uncertain = true;
        self.stage.remove_file(DATA).map_err(fixed)?;
        sync_dir(&self.stage)?;
        self.journal.partial_removed = true;
        self.persist()?;
        self.uncertain = false;
        Ok(())
    }
    fn persist(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(&self.journal).map_err(fixed)?;
        if bytes.len() > JOURNAL_LIMIT {
            return Err("Copy journal exceeds its bound".into());
        }
        let mut file = create_file(&self.stage, "journal.next")?;
        file.write_all(&bytes).map_err(fixed)?;
        file.sync_all().map_err(fixed)?;
        drop(file);
        self.stage
            .rename("journal.next", &self.stage, "journal.json")
            .map_err(fixed)?;
        sync_dir(&self.stage)
    }
}
fn create_file(dir: &Dir, name: &str) -> Result<cap_std::fs::File, String> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .follow(FollowSymlinks::No);
    dir.open_with(name, &options).map_err(fixed)
}
fn sync_dir(dir: &Dir) -> Result<(), String> {
    // Flush a readable handle reopened relative to the original capability;
    // cloning a Linux O_PATH directory would retain a non-flushable handle.
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    dir.open_with(".", &options)
        .map_err(fixed)?
        .sync_all()
        .map_err(fixed)
}
fn fixed<E: std::fmt::Display>(_error: E) -> String {
    "The original shared-folder copy could not be completed; retain its recovery record".into()
}

/// Worker commands are bounded and retain acknowledgments independently of UI.
enum StorageCommand {
    Stop,
    Chunk {
        identity: CopyIdentity,
        offset: u64,
        bytes: Vec<u8>,
        reply: oneshot::Sender<Result<u64, String>>,
    },
    Complete {
        identity: CopyIdentity,
        completion: CopyComplete,
    },
}
pub struct CopyOutcome {
    pub destination: CopyDestination,
    pub result: Result<DestinationReceipt, String>,
}
#[must_use = "Keep the original worker until join returns its destination/recovery owner"]
pub struct CopyWorker {
    sender: Option<mpsc::Sender<StorageCommand>>,
    worker: Option<JoinHandle<CopyOutcome>>,
    stop: CopyStop,
    identity: CopyIdentity,
    durable_bytes: Arc<AtomicU64>,
}
impl Drop for CopyWorker {
    fn drop(&mut self) {
        // Containment only: wake an idle worker rather than leave the retained
        // wake sender keeping blocking_recv alive. Drop is not an observed join;
        // normal app shutdown must retain this owner and call stop + join.
        self.stop.stop();
        self.sender.take();
    }
}
impl CopyWorker {
    pub fn start(mut destination: CopyDestination) -> Self {
        let (sender, mut receiver) = mpsc::channel(1);
        let stop = destination.stop_handle();
        let identity = destination.identity().clone();
        let durable_bytes = Arc::new(AtomicU64::new(destination.bytes()));
        let progress = durable_bytes.clone();
        *stop.wake_sender() = Some(sender.clone());
        let worker = tokio::task::spawn_blocking(move || {
            let result = loop {
                if destination.stop.requested() {
                    let _ = destination.cancel();
                    break Err("Copy stopped".into());
                }
                match receiver.blocking_recv() {
                    Some(StorageCommand::Stop) => {
                        let _ = destination.cancel();
                        break Err("Copy stopped".into());
                    }
                    Some(StorageCommand::Chunk {
                        identity,
                        offset,
                        bytes,
                        reply,
                    }) => {
                        let result = destination.write_chunk(&identity, offset, &bytes);
                        if let Ok(bytes) = &result {
                            progress.store(*bytes, Ordering::Release);
                        }
                        let failed = result.is_err();
                        let _ = reply.send(result);
                        if failed {
                            break Err(
                                "Copy storage failed; original recovery remains retained".into()
                            );
                        }
                    }
                    Some(StorageCommand::Complete {
                        identity,
                        completion,
                    }) => {
                        break destination
                            .verify(&identity, &completion)
                            .and_then(|()| destination.commit(&identity));
                    }
                    None => {
                        let _ = destination.cancel();
                        break Err("Copy input closed before verified completion".into());
                    }
                }
            };
            destination.stop.wake_sender().take();
            CopyOutcome {
                destination,
                result,
            }
        });
        Self {
            sender: Some(sender),
            worker: Some(worker),
            stop,
            identity,
            durable_bytes,
        }
    }
    /// Progress is actual durable local bytes, not delivery/commit/join proof.
    pub fn durable_progress(&self) -> (u64, u64) {
        (
            self.durable_bytes.load(Ordering::Acquire),
            self.identity.descriptor.size,
        )
    }
    pub fn stop_handle(&self) -> CopyStop {
        self.stop.clone()
    }
    pub fn stop(&mut self) {
        self.stop.stop();
        self.sender.take();
    }
    pub async fn write_chunk(
        &self,
        identity: &CopyIdentity,
        offset: u64,
        bytes: Vec<u8>,
    ) -> Result<u64, String> {
        if bytes.len() > wire::MAX_CHUNK_BYTES || self.stop.requested() {
            return Err("Copy is stopped or chunk exceeds bound".into());
        }
        let (reply, receive) = oneshot::channel();
        self.sender
            .as_ref()
            .ok_or("Copy worker stopped")?
            .send(StorageCommand::Chunk {
                identity: identity.clone(),
                offset,
                bytes,
                reply,
            })
            .await
            .map_err(fixed)?;
        receive.await.map_err(fixed)?
    }
    pub async fn complete(
        &mut self,
        identity: &CopyIdentity,
        completion: CopyComplete,
    ) -> Result<(), String> {
        self.sender
            .as_ref()
            .ok_or("Copy worker stopped")?
            .send(StorageCommand::Complete {
                identity: identity.clone(),
                completion,
            })
            .await
            .map_err(fixed)?;
        self.sender.take();
        Ok(())
    }
    /// Timeout retains the exact JoinHandle. It is not cleanup and never admits
    /// a replacement worker. Call again on this owner to observe actual closure.
    pub async fn join(&mut self, wait: Duration) -> Result<Option<CopyOutcome>, String> {
        let handle = self.worker.as_mut().ok_or("Copy worker already joined")?;
        match tokio::time::timeout(wait, handle).await {
            Err(_) => Ok(None),
            Ok(result) => {
                self.worker.take();
                result.map(Some).map_err(fixed)
            }
        }
    }
}

#[derive(Clone)]
pub struct CopyCancellation {
    storage: CopyStop,
    requester: RequestStop,
}
impl CopyCancellation {
    pub fn for_original(requester: &FolderRequester, worker: &CopyWorker) -> Result<Self, String> {
        if requester.context() != &worker.identity.context {
            return Err("Copy cleanup context changed".into());
        }
        Ok(Self {
            storage: worker.stop_handle(),
            requester: requester.stop_handle(),
        })
    }
    /// Independent of the UI progress channel and blocked filesystem task.
    /// Returns only local session-close acceptance; actual worker join is owed.
    pub async fn stop(&self) -> Result<(), String> {
        self.storage.stop();
        self.requester.close().await.map_err(fixed)
    }
}

/// Observations emitted synchronously by the retained receive operation. They
/// never transfer worker ownership or claim destination commit.
pub enum CopyProgress {
    Receiving { bytes: u64, total: u64 },
    Verifying,
}

/// Actual normal SDK range transport -> bounded durable worker. Caller retains
/// both original owners on error, then invokes independent Stop and joins them.
/// No implicit reopen/retry/replacement and no UI task owns worker lifetime.
pub async fn receive_copy(
    requester: &mut FolderRequester,
    worker: &mut CopyWorker,
    identity: &CopyIdentity,
    per_request: Duration,
    mut observe: impl FnMut(CopyProgress),
) -> Result<u64, String> {
    if requester.context() != &identity.context {
        return Err("Copy requester context changed".into());
    }
    let (mut offset, total) = worker.durable_progress();
    if offset != 0 || total != identity.descriptor.size {
        return Err("Copy worker progress belongs to another receive operation".into());
    }
    observe(CopyProgress::Receiving {
        bytes: offset,
        total,
    });
    while offset < identity.descriptor.size {
        if worker.stop.requested() {
            return Err("Copy stopped".into());
        }
        let length =
            (identity.descriptor.size - offset).min(u64::from(wire::MAX_READ_BYTES)) as u32;
        let (request, results) = requester
            .request(
                RequestOperation::ReadCopy {
                    token: identity.descriptor.token.clone(),
                    offset,
                    length,
                },
                per_request,
            )
            .await
            .map_err(fixed)?;
        let before = offset;
        for result in results {
            match result {
                FolderReadResult::Chunk {
                    offset: at,
                    bytes,
                    eof,
                } => {
                    if at != offset
                        || bytes.is_empty()
                        || eof && at + bytes.len() as u64 != identity.descriptor.size
                    {
                        return Err(
                            "Copy source ended early or returned an unexpected range".into()
                        );
                    }
                    let expected = at
                        .checked_add(bytes.len() as u64)
                        .ok_or("Copy offset overflow")?;
                    offset = worker.write_chunk(identity, at, bytes).await?;
                    if offset != expected || offset > identity.descriptor.size {
                        return Err("Copy durable progress changed".into());
                    }
                    observe(CopyProgress::Receiving {
                        bytes: offset,
                        total,
                    });
                }
                _ => return Err("Copy source failed or returned a different operation".into()),
            }
        }
        if offset - before != u64::from(length) {
            return Err("Copy range was incomplete".into());
        }
        requester.acknowledge(request).map_err(fixed)?;
    }
    observe(CopyProgress::Verifying);
    let (request, results) = requester
        .request(
            RequestOperation::FinishCopy {
                token: identity.descriptor.token.clone(),
            },
            per_request,
        )
        .await
        .map_err(fixed)?;
    let [FolderReadResult::CopyComplete { completion }] = results.as_slice() else {
        return Err("Copy has no source completion proof".into());
    };
    if !completion.matches(&identity.descriptor) {
        return Err("Copy source version changed".into());
    }
    worker.complete(identity, completion.clone()).await?;
    // Acknowledge only after the caller observes the worker's durable commit.
    // Return this pending request so the caller acknowledges only after actual
    // join yields a durable receipt, then CloseCopy and final session Close.
    Ok(request)
}

/// The descriptor is not acknowledged until a destination journal retains this
/// identity. The caller must either persist it and acknowledge `request`, or
/// keep the original session for Stop/cleanup; it must not reopen on ambiguity.
pub async fn open_copy(
    requester: &mut FolderRequester,
    item: String,
    operation: String,
    deadline: Duration,
) -> Result<(u64, CopyIdentity), String> {
    wire::validate_id(&operation).map_err(fixed)?;
    let (request, output) = requester
        .request(RequestOperation::OpenCopy { item: item.clone() }, deadline)
        .await
        .map_err(fixed)?;
    let [FolderReadResult::CopyOpened { descriptor }] = output.as_slice() else {
        return Err("Source did not open the selected copy".into());
    };
    if descriptor.item != item {
        return Err("Source copy item changed".into());
    }
    let identity = CopyIdentity {
        context: requester.context().clone(),
        descriptor: descriptor.clone(),
        operation,
    };
    identity.validate()?;
    Ok((request, identity))
}

/// Only a durable joined result permits acknowledging Finish. CloseCopy is
/// original-token cleanup; missing remote acknowledgment stays explicit.
pub async fn close_completed_copy(
    requester: &mut FolderRequester,
    identity: &CopyIdentity,
    finish_request: u64,
    receipt: &DestinationReceipt,
    deadline: Duration,
) -> Result<(), String> {
    if requester.context() != &identity.context || &receipt.identity != identity {
        return Err("Completed copy belongs to another context".into());
    }
    requester.acknowledge(finish_request).map_err(fixed)?;
    let (request, outputs) = requester
        .request(
            RequestOperation::CloseCopy {
                token: identity.descriptor.token.clone(),
            },
            deadline,
        )
        .await
        .map_err(fixed)?;
    match outputs.as_slice() {
        [FolderReadResult::CopyClosed { token }] if token == &identity.descriptor.token => {}
        _ => return Err("Original source cleanup acknowledgment was not observed".into()),
    }
    requester.acknowledge(request).map_err(fixed)?;
    requester.acknowledge_and_close().await.map_err(fixed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::app_unregister::AppRegistrationBinding;
    use centeral_sdk::protocol::{
        AppRecord, SessionPeerRecord, SessionRecord, SessionStatus, SessionTransport, Target,
    };
    fn identity() -> CopyIdentity {
        let app = AppRecord {
            id: "org.example.copytest".into(),
            display_name: "Copy test".into(),
            protocols: vec![wire::PROTOCOL.into()],
        };
        CopyIdentity {
            context: RequestContext {
                registration: AppRegistrationBinding {
                    account_public_key: "a".repeat(64),
                    provider_instance: "b".repeat(32),
                    app: app.clone(),
                    registration_revision: "registration1".into(),
                },
                session: SessionRecord {
                    id: "session1".into(),
                    owner_app: app.id,
                    target: Target::Device {
                        device_id: "c".repeat(64),
                    },
                    protocol: wire::PROTOCOL.into(),
                    transport: SessionTransport::ReliableStream,
                    status: SessionStatus::Open,
                    metadata: Default::default(),
                    created_at: 1,
                },
                peer: SessionPeerRecord {
                    session_id: "session1".into(),
                    account_public_key: "a".repeat(64),
                    device_id: "c".repeat(64),
                    initiated_by_local: true,
                },
                export_id: "export1".into(),
                export_revision: 1,
            },
            descriptor: CopyDescriptor {
                token: "copy1".into(),
                item: "item1".into(),
                version: "version1".into(),
                size: 3,
            },
            operation: "operation1".into(),
        }
    }
    fn completion(identity: &CopyIdentity, data: &[u8]) -> CopyComplete {
        let mut digest = TransferDigest::default();
        digest.update(data).unwrap();
        CopyComplete {
            token: identity.descriptor.token.clone(),
            version: identity.descriptor.version.clone(),
            size: data.len() as u64,
            sha256: digest.sha256(),
            eof: true,
        }
    }
    fn storage(identity: CopyIdentity) -> (tempfile::TempDir, CopyDestination) {
        let root = tempfile::tempdir().unwrap();
        let proof = RootProof::open_existing(root.path()).unwrap();
        let directory = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let owner =
            CopyDestination::create(directory, proof, identity, "saved.txt".into()).unwrap();
        (root, owner)
    }
    #[test]
    fn stop_fence_cannot_relabel_a_commit_already_admitted() {
        let stop = CopyStop {
            requested: Arc::new(AtomicBool::new(false)),
            phase: Arc::new(AtomicU8::new(COMMITTING)),
            wake: Arc::new(Mutex::new(None)),
        };
        stop.stop();
        assert!(stop.requested());
        assert!(stop.commit_may_have_started());
        let before = CopyStop {
            requested: Arc::new(AtomicBool::new(false)),
            phase: Arc::new(AtomicU8::new(OPEN)),
            wake: Arc::new(Mutex::new(None)),
        };
        before.stop();
        assert_eq!(before.phase.load(Ordering::Acquire), STOPPED);
    }
    #[test]
    fn real_staging_requires_exact_context_digest_eof_and_explicit_no_overwrite_commit() {
        let identity = identity();
        let (root, mut owner) = storage(identity.clone());
        let mut other = identity.clone();
        other.context.export_revision = 2;
        assert!(owner.write_chunk(&other, 0, b"abc").is_err());
        assert!(owner.write_chunk(&identity, 1, b"abc").is_err());
        owner.write_chunk(&identity, 0, b"abc").unwrap();
        assert!(owner.commit(&identity).is_err());
        assert!(
            owner
                .verify(&identity, &completion(&identity, b"abd"))
                .is_err()
        );
        let mut no_eof = completion(&identity, b"abc");
        no_eof.eof = false;
        assert!(owner.verify(&identity, &no_eof).is_err());
        owner
            .verify(&identity, &completion(&identity, b"abc"))
            .unwrap();
        assert!(!root.path().join("saved.txt").exists());
        let receipt = owner.commit(&identity).unwrap();
        assert_eq!(
            std::fs::read(root.path().join("saved.txt")).unwrap(),
            b"abc"
        );
        assert_eq!(receipt.bytes, 3);
        assert!(!receipt.remote_cleanup_observed);
        owner.cleanup_owned_partial().unwrap();
        assert!(
            !root
                .path()
                .join(".centeral-folder-copy-operation1/payload.partial")
                .exists()
        );
        assert!(
            root.path()
                .join(".centeral-folder-copy-operation1/journal.json")
                .exists()
        );
    }
    #[test]
    fn existing_destination_stop_and_selected_root_rename_do_not_commit() {
        let identity = identity();
        let (root, mut owner) = storage(identity.clone());
        std::fs::write(root.path().join("saved.txt"), b"keep").unwrap();
        owner.write_chunk(&identity, 0, b"abc").unwrap();
        owner
            .verify(&identity, &completion(&identity, b"abc"))
            .unwrap();
        assert!(owner.commit(&identity).is_err());
        assert_eq!(
            std::fs::read(root.path().join("saved.txt")).unwrap(),
            b"keep"
        );
        assert!(owner.cleanup_owned_partial().is_err());
        let (root, mut owner) = storage(identity.clone());
        owner.stop_handle().stop();
        assert!(owner.write_chunk(&identity, 0, b"abc").is_err());
        owner.cancel().unwrap();
        owner.cleanup_owned_partial().unwrap();
        assert!(!root.path().join("saved.txt").exists());
        let (root, mut owner) = storage(identity.clone());
        let moved = root.path().with_extension("moved-copy-test");
        std::fs::rename(root.path(), &moved).unwrap();
        assert!(owner.write_chunk(&identity, 0, b"abc").is_err());
        std::fs::rename(&moved, root.path()).unwrap();
    }
    #[tokio::test]
    async fn independent_stop_wakes_idle_worker_and_join_retains_original_owner() {
        let identity = identity();
        let (root, owner) = storage(identity);
        let mut worker = CopyWorker::start(owner);
        assert!(
            worker
                .join(Duration::from_millis(1))
                .await
                .unwrap()
                .is_none()
        );
        assert!(worker.worker.is_some());
        worker.stop_handle().stop();
        let mut outcome = worker
            .join(Duration::from_secs(2))
            .await
            .unwrap()
            .expect("actual original worker joined");
        assert!(outcome.result.is_err());
        outcome.destination.cleanup_owned_partial().unwrap();
        assert!(!root.path().join("saved.txt").exists());
    }
    #[tokio::test]
    async fn poisoned_wake_stops_idle_worker_and_retains_failed_cleanup() {
        let identity = identity();
        let (root, owner) = storage(identity.clone());
        let partial_identity = owner.partial_identity;
        let mut worker = CopyWorker::start(owner);
        assert_eq!(
            worker
                .write_chunk(&identity, 0, b"abc".to_vec())
                .await
                .unwrap(),
            3
        );
        assert!(
            worker
                .join(Duration::from_millis(1))
                .await
                .unwrap()
                .is_none()
        );

        let stage = root.path().join(".centeral-folder-copy-operation1");
        // Block cancellation journal persistence so join must retain recovery.
        std::fs::write(stage.join("journal.next"), b"blocked").unwrap();
        let stop = worker.stop_handle();
        let poison = std::panic::catch_unwind(|| {
            let _wake = stop.wake.lock().unwrap();
            panic!("deliberately poison the wake sender");
        });
        assert!(poison.is_err());
        assert!(stop.wake.is_poisoned());

        stop.stop();
        let outcome = worker.join(Duration::from_secs(2)).await.unwrap();
        if outcome.is_none() {
            // Let the idle worker exit when the test drops its command sender.
            stop.wake.lock().unwrap_err().into_inner().take();
        }
        let mut outcome = outcome.expect("stop woke and joined the original worker");
        assert_eq!(outcome.result.unwrap_err(), "Copy stopped");
        assert_eq!(outcome.destination.identity(), &identity);
        assert_eq!(outcome.destination.partial_identity, partial_identity);
        assert!(outcome.destination.cleanup_owned_partial().is_err());
        assert_eq!(std::fs::read(stage.join(DATA)).unwrap(), b"abc");
        assert!(!root.path().join("saved.txt").exists());
    }
    #[test]
    fn failed_cancellation_journal_retains_partial_and_blocks_cleanup() {
        let identity = identity();
        let (root, mut owner) = storage(identity.clone());
        owner.write_chunk(&identity, 0, b"abc").unwrap();
        std::fs::write(
            root.path()
                .join(".centeral-folder-copy-operation1/journal.next"),
            b"retained uncertain intent",
        )
        .unwrap();
        assert!(owner.cancel().is_err());
        assert!(owner.cleanup_owned_partial().is_err());
        assert_eq!(
            std::fs::read(
                root.path()
                    .join(".centeral-folder-copy-operation1/payload.partial")
            )
            .unwrap(),
            b"abc"
        );
    }
    #[tokio::test]
    async fn dropping_idle_control_wakes_original_worker_without_claiming_join() {
        let (root, destination) = storage(identity());
        let mut worker = CopyWorker::start(destination);
        // Test retains the exact original JoinHandle as an independent observer.
        let mut original = worker.worker.take().unwrap();
        drop(worker);
        let outcome = tokio::time::timeout(Duration::from_secs(2), &mut original)
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.result.is_err());
        assert!(!root.path().join("saved.txt").exists());
    }
    #[tokio::test]
    async fn worker_reports_durable_bytes_but_only_actual_join_returns_commit_receipt() {
        let identity = identity();
        let (root, destination) = storage(identity.clone());
        let mut worker = CopyWorker::start(destination);
        assert_eq!(
            worker
                .write_chunk(&identity, 0, b"abc".to_vec())
                .await
                .unwrap(),
            3
        );
        assert_eq!(worker.durable_progress(), (3, 3));
        assert!(!root.path().join("saved.txt").exists());
        worker
            .complete(&identity, completion(&identity, b"abc"))
            .await
            .unwrap();
        let mut outcome = worker
            .join(Duration::from_secs(2))
            .await
            .unwrap()
            .expect("actual join");
        assert_eq!(
            outcome.result.as_ref().unwrap().sha256,
            completion(&identity, b"abc").sha256
        );
        outcome.destination.cleanup_owned_partial().unwrap();
        assert_eq!(
            std::fs::read(root.path().join("saved.txt")).unwrap(),
            b"abc"
        );
    }
}
