//! Native Centeral-owned one-off sender. No standalone sync service or listener.
//! Keep the original actor until explicit local operation retirement completes.
use centeral_sdk::{
    Client,
    app_unregister::AppRegistrationBinding,
    file_transfer::{PROTOCOL, PREFERRED_CHUNK_BYTES, TransferDigest, TransferFrame,
        TransferFrameDecoder, TransferOffer},
    protocol::{DeviceRecord, Event, EventRecord, SessionPeerRecord, SessionRecord, SessionStatus, SessionWriteContext, Target},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::Duration,
};
#[path = "app/features/context.rs"]
mod context;
use context::Context;
#[path = "app/features/transfers_history_storage.rs"]
mod history_storage;
#[path = "app/features/transfers_operation_driver.rs"]
mod operation_driver;
// The exact old Engine journal suite is still enrolled by transfer_goodput
// in this same lib-test graph. It relies on its old parent Engine types.
#[cfg(test)]
macro_rules! transfer_operation_journal_tests { () => {} }
#[path = "app/features/transfers_operation_journal.rs"]
mod operation_journal;
pub(crate) use operation_journal::Journal;
use operation_journal::{AdmissionCapacity,Intent};
use centeral_sdk::control_file_exchange::{ControlFileFailure,ControlFileFailureReason};
pub(crate) use operation_journal::Scope;
pub(crate) use operation_driver::{Failure as NativeOperationFailure, SessionApi as NativeOperationApi};

pub(crate) const APP_ID: &str = "com.smallthingz.centeral.files";
fn describe(e: impl std::fmt::Display) -> String { e.to_string() }
fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
const CHANGED: &str = "The original file-transfer owner or peer changed";
const UNKNOWN: &str = "The original file-transfer operation needs resolution";

/// Caller-selected file descriptor. No path, app-ID or endpoint from the caller.
/// The existing native owner supplies the actual Context and exact selected peer.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Request {
    // Caller-owned pre-spawn attempt correlation, never an authority grant.
    offer_id: String,
    account: String,
    device: String,
    peer_added_at: u64,
    name: String,
    size: u64,
    sha256: String,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum State { Prepared, AwaitingAcceptance, Sending, FinishDispatched, ReceiverSaved, Completed, LocalStopped, Unresolved }
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    request: Request,
    offer: TransferOffer,
    scope: Scope,
    registration: AppRegistrationBinding,
    status: State,
    acknowledged: u64,
}

fn create_tree(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => return Err("Invalid owned history directory".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
        Err(e) => return Err(describe(e)),
    }
    create_tree(path.parent().ok_or("No history parent")?)?;
    history_storage::create_directory(path)
}
/// Share the *same* history owner lock with the old engine, never another
/// registration owner or separate operation namespace for the same app.
fn history(config_dir: &Path, account: &str) -> Result<(PathBuf, File), String> {
    let root = config_dir.join("file-transfers").join(account);
    create_tree(&root)?;
    let meta = fs::symlink_metadata(&root).map_err(describe)?;
    if !meta.is_dir() || meta.mode() & 0o077 != 0 ||
        meta.uid() != rustix::process::geteuid().as_raw() {
        return Err("Transfer history is not privately owned".into());
    }
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .mode(0o600).custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(root.join("owner.lock")).map_err(describe)?;
    let meta = lock.metadata().map_err(describe)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 ||
        meta.uid() != rustix::process::geteuid().as_raw() {
        return Err("Invalid transfer history owner lock".into());
    }
    lock.try_lock().map_err(|_| "Original transfer history owner is busy".to_string())?;
    Ok((root, lock))
}
#[derive(Clone,Debug,Serialize,Deserialize,PartialEq,Eq)]
#[serde(deny_unknown_fields)]
struct AdmissionRecord{request:Request,offer:TransferOffer,scope:Scope,registration:AppRegistrationBinding}
#[derive(Clone,Debug,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
struct FailureRecord{reason:u8,pending:u8,exhausted:u8,free:u8}
#[derive(Clone,Copy)]
struct PreparationFailure{reason:ControlFileFailureReason,capacity:Option<AdmissionCapacity>}
impl PreparationFailure{
    fn new(reason:ControlFileFailureReason)->Self{Self{reason,capacity:None}}
    fn record(self)->FailureRecord{
        let (pending,exhausted,free)=self.capacity.map(|v|(v.pending,v.exhausted,v.free)).unwrap_or((255,255,255));
        FailureRecord{reason:self.reason as u8,pending,exhausted,free}
    }
}
fn append_marker<T:Serialize>(root:&Path,name:&str,value:&T)->Result<(),String>{
    let bytes=serde_json::to_vec(value).map_err(describe)?;
    if bytes.len()>32*1024{return Err("Original admission marker exceeds bound".into());}
    let mut file=OpenOptions::new().write(true).create_new(true).mode(0o600)
        .open(root.join(name)).map_err(describe)?;
    file.write_all(&bytes).map_err(describe)?;file.sync_all().map_err(describe)?;
    history_storage::sync_directory(root)
}
fn read_marker<T:serde::de::DeserializeOwned>(root:&Path,name:&str)->Result<T,String>{
    let meta=fs::symlink_metadata(root).map_err(describe)?;
    let uid=rustix::process::geteuid().as_raw();
    if !meta.is_dir()||meta.uid()!=uid||meta.mode()&0o077!=0{return Err(UNKNOWN.into());}
    let file=OpenOptions::new().read(true).custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(root.join(name)).map_err(describe)?;
    let meta=file.metadata().map_err(describe)?;
    if !meta.is_file()||meta.uid()!=uid||meta.mode()&0o077!=0||meta.nlink()!=1||meta.len()>32*1024{return Err(UNKNOWN.into());}
    let mut bytes=Vec::new();file.take(32*1024+1).read_to_end(&mut bytes).map_err(describe)?;
    if bytes.len()>32*1024{return Err(UNKNOWN.into());}
    serde_json::from_slice(&bytes).map_err(describe)
}
/// Positively reserved before acknowledging the native actor. The same
/// exclusive account history lock is retained through staging and worker
/// retirement. No source bytes or session operation are created here.
pub(crate) struct NativeAdmissionReservation{record:AdmissionRecord,root:PathBuf,receipt_root:PathBuf,lock:Arc<File>}
impl NativeAdmissionReservation{
    pub(crate) fn reserve(config_dir:&Path,scope:Scope,peer:String,peer_added_at:u64,registration:AppRegistrationBinding,offer:TransferOffer)->Result<Self,String>{
        let request=Request{offer_id:offer.id.clone(),account:scope.account_id.clone(),device:peer,peer_added_at,
            name:offer.file_name.clone(),size:offer.size,sha256:offer.sha256.clone()};
        if !valid_id(&scope.account_id)||!valid_id(&scope.device_id)||!valid_id(&scope.endpoint_marker)
            ||!valid_id(&request.device)||validated_offer(&request)?!=offer||registration.account_public_key!=scope.account_id{
            return Err(CHANGED.into());
        }
        registration.validate_for(APP_ID).map_err(describe)?;
        let (root,lock)=history(config_dir,&scope.account_id)?;
        let receipts=root.join("direct-receipts");create_tree(&receipts)?;
        let receipt_root=receipts.join(&offer.id);
        // Exclusive root is the same original-ID fence used by the old broker.
        fs::DirBuilder::new().mode(0o700).create(&receipt_root).map_err(describe)?;
        history_storage::sync_directory(&receipts)?;
        let record=AdmissionRecord{request,offer,scope,registration};
        append_marker(&receipt_root,"admission.json",&record)?;
        Ok(Self{record,root,receipt_root,lock:Arc::new(lock)})
    }
    fn record_failure(&self,failure:PreparationFailure)->Result<(),String>{
        // Prepared must be durably appended before admitting any operation.
        // A present (even incomplete) phase record is not negative evidence.
        match fs::symlink_metadata(self.receipt_root.join("00000000000000000000.json")){
            Err(error) if error.kind()==std::io::ErrorKind::NotFound=>{},
            Ok(_)=>return Ok(()),
            Err(error)=>return Err(describe(error)),
        }
        append_marker(&self.receipt_root,"failure.json",&failure.record())
    }
    pub(crate) fn fail_before_worker(&self,reason:ControlFileFailureReason)->Result<(),String>{
        self.record_failure(PreparationFailure::new(reason))
    }
}
/// Only after positive registry retirement. The durable negative marker is
/// distinct from Prepared/Unresolved/remote save receipts.
pub(crate) fn read_exact_nonadmission(root:&Path,account:&str,peer:&str,peer_added_at:u64,offer_id:&str,local_device:&str)->Result<ControlFileFailure,String>{
    match fs::symlink_metadata(root.join("00000000000000000000.json")){
        Err(error) if error.kind()==std::io::ErrorKind::NotFound=>{},_=>return Err(UNKNOWN.into()),
    }
    let row:AdmissionRecord=read_marker(root,"admission.json")?;
    if row.request.account!=account||row.request.device!=peer||row.request.peer_added_at!=peer_added_at
        ||row.request.offer_id!=offer_id||row.offer.id!=offer_id||row.scope.account_id!=account
        ||row.scope.device_id!=local_device||!valid_id(&row.scope.endpoint_marker)
        ||validated_offer(&row.request)?!=row.offer||row.registration.account_public_key!=account{
        return Err(CHANGED.into());
    }
    row.registration.validate_for(APP_ID).map_err(describe)?;
    if !row.registration.app.protocols.iter().any(|p|p==PROTOCOL){return Err(CHANGED.into());}
    let failure:FailureRecord=read_marker(root,"failure.json")?;
    let reason=ControlFileFailureReason::parse(failure.reason).map_err(describe)?;
    Ok(ControlFileFailure{offer_id:offer_id.into(),account:account.into(),device:peer.into(),size:row.offer.size,sha256:row.offer.sha256,
        reason,pending:failure.pending,exhausted:failure.exhausted,free:failure.free})
}
/// Append-only exact phase receipts, one original offer directory, no full source
/// path or payload. Force each immutable new record before returning.
fn append(root: &Path, sequence: u64, receipt: &Receipt) -> Result<(), String> {
    let data = serde_json::to_vec(receipt).map_err(describe)?;
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600)
        .open(root.join(format!("{sequence:020}.json"))).map_err(describe)?;
    file.write_all(&data).map_err(describe)?;
    file.sync_all().map_err(describe)?;
    history_storage::sync_directory(root)
}
/// Copy the explicitly selected descriptor once, into the original private
/// exclusive stage. A pinned inode alone cannot prevent concurrent writes to
/// the selected file before the receiver sees bytes. Never expose that mutable
/// source to the network; hash the actual stage and retain its original FD.
async fn stage_file(mut source: File, root: PathBuf, offer: TransferOffer,
                    stop: Arc<AtomicBool>) -> Result<(File, bool), String> {
    tokio::task::spawn_blocking(move || {
        let meta = source.metadata().map_err(describe)?;
        if !meta.is_file() || meta.len() != offer.size { return Err(CHANGED.into()); }
        use rustix::fs::{SealFlags, fcntl_get_seals};
        let immutable = SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL;
        // An already-sealed descriptor is genuinely immutable. Do not copy it
        // or allocate a new in-memory whole-file buffer. FUTURE_WRITE alone is
        // insufficient (existing writable mappings would remain).
        if fcntl_get_seals(&source).is_ok_and(|seals| seals.contains(immutable)) {
            hash_original(&mut source, &offer, &stop)?;
            return Ok((source, false));
        }
        let path = root.join("source.stage");
        let mut stage = OpenOptions::new().read(true).write(true).create_new(true)
            .mode(0o600).custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&path).map_err(describe)?;
        let stage_identity = stage.metadata().map_err(describe)?;
        let result = (|| {
            // Same-filesystem CoW snapshot when supported: no full source copy.
            // A failed clone has no authority; reset our exclusive destination
            // before the ordinary bounded copy fallback.
            if rustix::fs::ioctl_ficlone(&stage, &source).is_ok() {
                hash_original(&mut stage, &offer, &stop)?;
            } else {
                stage.set_len(0).map_err(describe)?;
                stage.seek(SeekFrom::Start(0)).map_err(describe)?;
                source.seek(SeekFrom::Start(0)).map_err(describe)?;
                let mut digest = TransferDigest::default();
                let mut buf = vec![0; PREFERRED_CHUNK_BYTES];
                loop {
                    if stop.load(Ordering::Acquire) { return Err("Cancelled".into()); }
                    let n = source.read(&mut buf).map_err(describe)?;
                    if n == 0 { break; }
                    digest.update(&buf[..n]).map_err(describe)?;
                    if digest.bytes() > offer.size { return Err(CHANGED.into()); }
                    stage.write_all(&buf[..n]).map_err(describe)?;
                }
                digest.verify(&offer).map_err(describe)?;
            }
            stage.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o400)).map_err(describe)?;
            stage.sync_all().map_err(describe)?;
            history_storage::sync_directory(&root)?;
            let original = stage.metadata().map_err(describe)?;
            let opened = OpenOptions::new().read(true)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&path).map_err(describe)?;
            let read = opened.metadata().map_err(describe)?;
            if !read.is_file() || read.nlink() != 1 || read.dev() != original.dev() ||
                read.ino() != original.ino() || read.len() != offer.size {
                return Err(CHANGED.into());
            }
            Ok(opened)
        })();
        drop(stage);
        if result.is_err() {
            // No external admission is possible before prepare returns. Remove
            // only this exact exclusive stage under the retained original root.
            if fs::symlink_metadata(&path).is_ok_and(|named| named.is_file() &&
                named.nlink() == 1 && named.dev() == stage_identity.dev() &&
                named.ino() == stage_identity.ino()) {
                let _ = fs::remove_file(&path);
                let _ = history_storage::sync_directory(&root);
            }
        }
        result.map(|file| (file, true))
    }).await.map_err(describe)?
}
fn hash_original(file: &mut File, offer: &TransferOffer, stop: &AtomicBool) -> Result<(), String> {
    file.seek(SeekFrom::Start(0)).map_err(describe)?;
    let mut digest = TransferDigest::default();
    let mut bytes = vec![0; PREFERRED_CHUNK_BYTES];
    loop {
        if stop.load(Ordering::Acquire) { return Err("Cancelled".into()); }
        let n = file.read(&mut bytes).map_err(describe)?;
        if n == 0 { break; }
        digest.update(&bytes[..n]).map_err(describe)?;
        if digest.bytes() > offer.size { return Err(CHANGED.into()); }
    }
    digest.verify(offer).map_err(describe)?;
    file.seek(SeekFrom::Start(0)).map_err(describe)?;
    Ok(())
}
/// Private typed file actor API. Existing socket-based clients and the
/// in-process Provider owner use this same original broker and journal.
/// No arbitrary external Request, app id, endpoint or path is provided
/// through this actor interface.
pub(crate) trait DirectFileApi: operation_driver::SessionApi {
    fn account_id(&self) -> impl std::future::Future<Output = Result<String, String>> + Send;
    fn app_registration_binding(&self) -> impl std::future::Future<Output = Result<Option<AppRegistrationBinding>, String>> + Send;
    fn devices(&self) -> impl std::future::Future<Output = Result<Vec<DeviceRecord>, String>> + Send;
    fn current_session(&self, id: &str) -> impl std::future::Future<Output = Result<Option<SessionRecord>, String>> + Send;
    fn session_peer(&self, id: &str) -> impl std::future::Future<Output = Result<SessionPeerRecord, String>> + Send;
    fn session_write_context(&self, id: &str) -> impl std::future::Future<Output = Result<SessionWriteContext, String>> + Send;
    fn session_write_if_current(&self, context: SessionWriteContext, payload: Vec<u8>) -> impl std::future::Future<Output = Result<(), String>> + Send;
    fn wait_events(&self, after: u64, limit: u32, timeout: Duration) -> impl std::future::Future<Output = Result<Vec<EventRecord>, String>> + Send;
    /// Only the native typed provider implements recovery of another exact,
    /// already terminal old owner. Generic/fixture clients are not granted
    /// admission or retirement authority for an unrelated immutable offer.
    fn recover_terminal_debt(&self,_journal:&Journal,_current:&Scope,_debt:&RetirementDebt)
        -> impl std::future::Future<Output=Result<(),String>>+Send {
        async { Err("Original native cleanup owner unavailable".into()) }
    }
    /// Cleanup may use a stricter native original-ledger fence instead of
    /// requiring a still-active peer; existing Client retains exact behavior.
    fn verify_retirement(&self,scope:&Scope,registration:&AppRegistrationBinding,peer:&str,peer_added_at:u64)
        -> impl std::future::Future<Output=Result<(),String>>+Send where Self:Sized {
        async move { require_original_fields(self,scope,registration,peer,peer_added_at).await }
    }
}
impl DirectFileApi for Client {
    async fn account_id(&self) -> Result<String, String> {
        Ok(Client::identity(self).await.map_err(describe)?.0)
    }
    async fn app_registration_binding(&self) -> Result<Option<AppRegistrationBinding>, String> {
        Client::app_registration_binding(self).await.map_err(describe)
    }
    async fn devices(&self) -> Result<Vec<DeviceRecord>, String> {
        Client::devices(self).await.map_err(describe)
    }
    async fn current_session(&self, id: &str) -> Result<Option<SessionRecord>, String> {
        Client::current_session(self, id).await.map_err(describe)
    }
    async fn session_peer(&self, id: &str) -> Result<SessionPeerRecord, String> {
        Client::session_peer(self, id).await.map_err(describe)
    }
    async fn session_write_context(&self, id: &str) -> Result<SessionWriteContext, String> {
        Client::session_write_context(self, id).await.map_err(describe)
    }
    async fn session_write_if_current(&self, context: SessionWriteContext, payload: Vec<u8>) -> Result<(), String> {
        Client::session_write_if_current(self, context, payload).await.map_err(describe)
    }
    async fn wait_events(&self, after: u64, limit: u32, timeout: Duration) -> Result<Vec<EventRecord>, String> {
        Client::wait_events(self, after, limit, timeout).await.map_err(describe)
    }
}

async fn require_original(client: &impl DirectFileApi, scope: &Scope, registration: &AppRegistrationBinding,
                          request: &Request) -> Result<(), String> {
    require_original_fields(client,scope,registration,&request.device,request.peer_added_at).await
}
async fn require_original_fields(client:&impl DirectFileApi,scope:&Scope,registration:&AppRegistrationBinding,
                                 peer_id:&str,peer_added_at:u64)->Result<(),String>{
        if client.account_id().await? != scope.account_id ||
            client.app_registration_binding().await.map_err(describe)?.as_ref() != Some(registration) {
            return Err(CHANGED.into());
        }
        let devices = client.devices().await.map_err(describe)?;
        let mut local = devices.iter().filter(|row| row.current);
        let mut peer = devices.iter().filter(|row| row.id == peer_id);
        if !local.next().is_some_and(|row| !row.revoked && row.id == scope.device_id) ||
            local.next().is_some() ||
            !peer.next().is_some_and(|row| !row.current && !row.revoked &&
                row.added_at == peer_added_at) ||
            peer.next().is_some() { return Err(CHANGED.into()); }
        Ok(())
    }

fn validated_offer(request: &Request) -> Result<TransferOffer, String> {
    let offer = TransferOffer { id:request.offer_id.clone(), file_name:request.name.clone(),
        size:request.size, sha256:request.sha256.clone() };
    offer.validate().map_err(describe)?;
    Ok(offer)
}

/// Immutable old terminal receipt and matching local operation. No source
/// descriptor or original transport route can be obtained from this value.
pub(crate) struct RetirementDebt {
    pub(crate) offer: TransferOffer,
    pub(crate) scope: Scope,
    pub(crate) registration: AppRegistrationBinding,
    pub(crate) peer: String,
    pub(crate) peer_added_at: u64,
    operation: Intent,
}
impl RetirementDebt {
    fn from_exact(row:Receipt,intent:&Intent,current:&Scope,registration:&AppRegistrationBinding)->Result<Self,String>{
        if !matches!(row.status,State::Unresolved|State::LocalStopped|State::ReceiverSaved)
            || row.scope!=intent.origin || row.scope.account_id!=current.account_id
            || row.scope.device_id!=current.device_id || &row.registration!=registration
            || row.request.offer_id!=intent.transfer_id || row.offer.id!=intent.transfer_id
            || intent.target!=(Target::Device{device_id:row.request.device.clone()})
            || row.offer.metadata().map_err(describe)?!=intent.metadata {
            return Err("Original terminal file debt binding unavailable".into());
        }
        Ok(Self{offer:row.offer,scope:row.scope,registration:row.registration,
            peer:row.request.device,peer_added_at:row.request.peer_added_at,operation:intent.clone()})
    }
    /// Uses only the already sealed immutable old operation and journal.
    /// The API must be a distinct cleanup-only owner for the same old offer.
    pub(crate) async fn settle(&self,journal:&Journal,api:&impl NativeOperationApi,current:&Scope)->Result<(),String>{
        if journal.pending_for_transfer(&self.offer.id).await?.as_ref()!=Some(&self.operation){
            return Err("Original file debt changed before retirement".into());
        }
        operation_driver::settle_exact_retained(journal,api,current,&self.operation).await
    }
}
async fn recover_terminal_debts(api:&impl DirectFileApi,journal:&Journal,receipts:&Path,current:&Scope,
    registration:&AppRegistrationBinding,new_id:&str,stop:&AtomicBool)->Result<(),String>{
    // Reject same ID before even observing other lanes. At most four retained
    // intents from the existing bounded journal, never a scan of receipt roots.
    journal.admission_capacity(current,new_id)?;
    let pending=journal.pending().await?;
    if pending.is_empty(){return Ok(());}
    let devices=api.devices().await.map_err(describe)?;
    let budget=std::time::Instant::now()+Duration::from_secs(2);
    for intent in pending {
        if stop.load(Ordering::Acquire){return Err("Cancelled".into());}
        // Don't begin another debt once the local recovery budget elapses.
        // Never cancel an already started durable journal write: that would
        // permit a new lane to race a persistence worker. Native recovery has
        // at most three local-only query/close/retire rounds and no peer I/O.
        if std::time::Instant::now()>=budget{break;}
        let Target::Device{device_id}= &intent.target else {continue};
        let mut peers=devices.iter().filter(|row|row.id==*device_id&&!row.current&&!row.revoked);
        let Some(peer)=peers.next() else{continue};
        if peers.next().is_some(){continue;}
        let Ok(row)=read_exact_receipt(&receipts.join(&intent.transfer_id),&current.account_id,
            device_id,peer.added_at,&intent.transfer_id,&current.device_id) else{continue};
        let Ok(debt)=RetirementDebt::from_exact(row,&intent,current,registration)else{continue};
        // An exact retirement failure leaves this lane pending, not a reason to
        // infer success or repeat its Open. Other already empty lanes remain usable.
        let _=api.recover_terminal_debt(journal,current,&debt).await;
        journal.admission_capacity(current,new_id)?; // abort any uncertain storage write
    }
    Ok(())
}

struct Broker<A: DirectFileApi = Client> {
    _lock: Arc<File>,
    client: A,
    journal: Journal,
    source: Option<File>,
    staged_on_disk: bool,
    receipt: Receipt,
    receipt_root: PathBuf,
    sequence: u64,
    stop: Arc<AtomicBool>,
    session: Option<SessionRecord>,
    guard: Option<SessionWriteContext>,
    after: u64,
    decoder: TransferFrameDecoder,
    frames: std::collections::VecDeque<TransferFrame>,
    report: Option<Arc<dyn Fn(PublicReceipt) + Send + Sync>>,
}
impl Broker<Client> {
    /// Existing independently owned socket fixture/entry. The shared Provider
    /// actor uses prepare_with_api rather than opening another local client.
    async fn prepare(context: Context, request: Request, source: File,
                     expected_registration: AppRegistrationBinding,
                     stop: Arc<AtomicBool>) -> Result<Self, String> {
        if !valid_id(&context.account_id) || request.account != context.account_id ||
            !valid_id(&request.device) { return Err(CHANGED.into()); }
        let offer = validated_offer(&request)?;
        let client = Client::connect_to_endpoint(APP_ID, context.endpoint.clone()).await.map_err(describe)?;
        let scope = operation_driver::live_scope(&client, &context).await?;
        Self::prepare_verified_with_api(client, &context.config_dir, scope, request, offer, source,
            expected_registration, stop,None,&mut PreparationFailure::new(ControlFileFailureReason::OwnerChanged)).await
    }
}
impl<A: DirectFileApi> Broker<A> {
    /// The actual retained in-process Provider constructs this owner with its
    /// exact private config directory, captured account/device/generation
    /// marker, reviewed registration and trusted descriptor. Never deserialize
    /// any of those from an external request. Same broker, no new transport.
    async fn prepare_verified_with_api(client: A, config_dir: &Path, scope: Scope,
                     request: Request, offer: TransferOffer, source: File,
                     expected_registration: AppRegistrationBinding,
                     stop: Arc<AtomicBool>, reservation:Option<&NativeAdmissionReservation>, failure:&mut PreparationFailure) -> Result<Self, String> {
        failure.reason=ControlFileFailureReason::OwnerChanged;
        if !valid_id(&scope.account_id) || !valid_id(&scope.device_id) ||
            !valid_id(&scope.endpoint_marker) || request.account != scope.account_id ||
            !valid_id(&request.device) { return Err(CHANGED.into()); }
        let registration = client.app_registration_binding().await.map_err(describe)?
            .ok_or("Centeral's original file-transfer registration is unavailable")?;
        registration.validate_for(APP_ID).map_err(describe)?;
        if registration != expected_registration || registration.account_public_key != request.account ||
            !registration.app.protocols.iter().any(|p| p == PROTOCOL) {
            return Err(CHANGED.into());
        }
        // Never auto-register or rewrite the existing application or resolve old
        // debts as part of a fresh request.
        require_original(&client, &scope, &registration, &request).await?;
        failure.reason=ControlFileFailureReason::Cancelled;
        if stop.load(Ordering::Acquire) { return Err("Cancelled".into()); }
        failure.reason=ControlFileFailureReason::ReservationStorage;
        let (root,lock,receipt_root)=if let Some(reserved)=reservation{
            if reserved.record!=(AdmissionRecord{request:request.clone(),offer:offer.clone(),scope:scope.clone(),registration:registration.clone()}){
                failure.reason=ControlFileFailureReason::OwnerChanged;return Err(CHANGED.into());
            }
            (reserved.root.clone(),reserved.lock.clone(),reserved.receipt_root.clone())
        }else{
            let (root,lock)=history(config_dir,&scope.account_id)?;
            let receipts=root.join("direct-receipts");create_tree(&receipts)?;
            let receipt_root=receipts.join(&offer.id);
            match fs::symlink_metadata(&receipt_root){
                Ok(_)=>return Err("Original transfer attempt already exists; observe its exact status".into()),
                Err(error) if error.kind()==std::io::ErrorKind::NotFound=>{},Err(error)=>return Err(describe(error)),
            }
            (root,Arc::new(lock),receipt_root)
        };
        let receipts=root.join("direct-receipts");
        failure.reason=ControlFileFailureReason::JournalUnavailable;
        let journal = Journal::open(root.clone(), scope.clone()).await?;
        recover_terminal_debts(&client,&journal,&receipts,&scope,&registration,&offer.id,&stop).await?;
        let capacity=journal.admission_capacity(&scope,&offer.id)?;
        failure.capacity=Some(capacity);
        if capacity.free==0 {
            failure.reason=ControlFileFailureReason::LanesUnavailable;
            return Err(format!("File-operation lanes unavailable: {} pending, {} exhausted, {} free",capacity.pending,capacity.exhausted,capacity.free));
        }
        let receipt = Receipt { request, offer, scope, registration, status: State::Prepared, acknowledged: 0 };
        failure.reason=ControlFileFailureReason::ReservationStorage;
        if reservation.is_none(){fs::DirBuilder::new().mode(0o700).create(&receipt_root).map_err(describe)?;history_storage::sync_directory(&receipts)?;}
        failure.reason=ControlFileFailureReason::SourceInvalid;
        let (source, staged_on_disk) = stage_file(source, receipt_root.clone(), receipt.offer.clone(), stop.clone()).await?;
        failure.reason=ControlFileFailureReason::ReservationStorage;
        append(&receipt_root, 0, &receipt)?;
        let mut actor = Self { _lock: lock, client, journal, source: Some(source), staged_on_disk, receipt,
            receipt_root, sequence: 0, stop, session: None, guard: None, after: 0,
            decoder: TransferFrameDecoder::default(), frames: Default::default(), report: None };
        if let Err(error) = actor.original_current().await {
            let _ = actor.record(State::Unresolved);
            let _ = actor.retire_stage();
            return Err(error);
        }
        Ok(actor)
    }

    /// Set the single local observation callback after actual Prepared is
    /// durably retained. Caller disconnect may stop observing, but callback
    /// failure must not abort the original accepted actor.
    fn observe(&mut self, report: Arc<dyn Fn(PublicReceipt) + Send + Sync>) {
        report(PublicReceipt::from(&self.status()));
        self.report = Some(report);
    }

    /// Shared settlement of the original retained actor. The in-process
    /// owner supplies an explicit actor-owned stop token; no process-global
    /// SIGINT listener in this path and no inferred remote rollback.
    async fn finish_retained(&mut self, result: Result<(), String>) -> Result<(), String> {
        if result.is_err() && self.stop.load(Ordering::Acquire) {
            let _ = self.stop_original().await;
        }
        if let Some(report) = &self.report {
            report(PublicReceipt::from(&self.status()));
        }
        result
    }

    fn status(&self) -> Receipt { self.receipt.clone() }
    fn record(&mut self, status: State) -> Result<(), String> {
        // Poison on uncertain persistence; never retry a phase receipt.
        self.sequence = self.sequence.checked_add(1).ok_or(UNKNOWN)?;
        self.receipt.status = status;
        if let Err(e) = append(&self.receipt_root, self.sequence, &self.receipt) {
            self.receipt.status = State::Unresolved;
            self.stop.store(true, Ordering::Release);
            return Err(e);
        }
        if let Some(report) = &self.report { report(PublicReceipt::from(&self.receipt)); }
        Ok(())
    }
    async fn original_current(&self) -> Result<(), String> {
        require_original(&self.client, &self.receipt.scope, &self.receipt.registration,
            &self.receipt.request).await
    }
    async fn route_current(&self) -> Result<(), String> {
        self.original_current().await?;
        let expected = self.session.as_ref().ok_or(CHANGED)?;
        let mut opened = expected.clone();
        opened.status = SessionStatus::Open;
        if self.client.current_session(&opened.id).await.map_err(describe)?.as_ref() != Some(&opened) {
            return Err(CHANGED.into());
        }
        let peer = self.client.session_peer(&opened.id).await.map_err(describe)?;
        if !peer.initiated_by_local || peer.session_id != opened.id ||
            peer.account_public_key != self.receipt.request.account ||
            peer.device_id != self.receipt.request.device { return Err(CHANGED.into()); }
        Ok(())
    }
    async fn read_frame(&mut self) -> Result<TransferFrame, String> {
        let id = self.session.as_ref().ok_or(CHANGED)?.id.clone();
        loop {
            if self.stop.load(Ordering::Acquire) { return Err("Cancelled".into()); }
            if let Some(frame) = self.frames.pop_front() {
                self.route_current().await?;
                let original = self.guard.as_ref().ok_or(CHANGED)?;
                if self.client.session_write_context(&original.session_id).await.map_err(describe)? != *original {
                    return Err(CHANGED.into());
                }
                return Ok(frame);
            }
            self.original_current().await?;
            for row in self.client.wait_events(self.after, 64, Duration::from_millis(250)).await.map_err(describe)? {
                if row.sequence <= self.after { return Err(CHANGED.into()); }
                self.after = row.sequence;
                match row.event {
                    Event::SessionData { session_id, payload } if session_id == id => {
                        self.frames.extend(self.decoder.push(&payload).map_err(describe)?);
                        if self.frames.len() > 64 { return Err(CHANGED.into()); }
                    }
                    Event::SessionChanged(session) if session.id == id &&
                        matches!(session.status, SessionStatus::Closed | SessionStatus::Rejected) => {
                        if self.frames.is_empty() { return Err("Recipient closed the original offer".into()); }
                    }
                    _ => {}
                }
            }
        }
    }
    async fn write(&self, frame: TransferFrame) -> Result<(), String> {
        if self.stop.load(Ordering::Acquire) { return Err("Cancelled".into()); }
        self.route_current().await?;
        let original = self.guard.as_ref().ok_or(CHANGED)?;
        // Never obtain a replacement guard. Compare the authenticated route and
        // current exact original context before the atomic native guarded write.
        if self.client.session_write_context(&original.session_id).await.map_err(describe)? != *original {
            return Err(CHANGED.into());
        }
        self.client.session_write_if_current(original.clone(), frame.encode().map_err(describe)?)
            .await.map_err(|_| UNKNOWN.to_string())?;
        self.route_current().await
    }
    async fn transfer(&mut self) -> Result<(), String> {
        self.original_current().await?;
        if self.stop.load(Ordering::Acquire) { return Err("Cancelled".into()); }
        self.record(State::AwaitingAcceptance)?;
        let (_, session) = operation_driver::admit_guarded(&self.journal, &self.client,
            &self.receipt.scope, self.receipt.offer.id.clone(),
            Target::Device { device_id: self.receipt.request.device.clone() },
            self.receipt.offer.metadata().map_err(describe)?, &self.stop).await?;
        self.session = Some(session);
        let session = self.session.as_ref().ok_or(CHANGED)?.clone();
        loop {
            if self.stop.load(Ordering::Acquire) { return Err("Cancelled".into()); }
            self.original_current().await?;
            let current = self.client.current_session(&session.id).await.map_err(describe)?.ok_or(CHANGED)?;
            let mut expected = session.clone();
            expected.status = current.status;
            if current != expected { return Err(CHANGED.into()); }
            match current.status {
                SessionStatus::Requested => tokio::time::sleep(Duration::from_millis(100)).await,
                SessionStatus::Open => break,
                SessionStatus::Closed | SessionStatus::Rejected => return Err("Recipient declined the original offer".into()),
            }
        }
        self.route_current().await?;
        let guard = self.client.session_write_context(&session.id).await.map_err(describe)?;
        if guard.expected_account != self.receipt.scope.account_id ||
            guard.expected_local_device != self.receipt.scope.device_id ||
            guard.expected_peer_device != self.receipt.request.device ||
            guard.expected_protocol != PROTOCOL || !guard.expected_initiated_by_local ||
            guard.session_id != session.id || guard.session_created_at != session.created_at ||
            guard.local_policy_revision.is_some() { return Err(CHANGED.into()); }
        self.guard = Some(guard);
        if !matches!(self.read_frame().await?, TransferFrame::Checkpoint { next_offset: 0 }) {
            return Err("Fresh offer did not receive initial acceptance checkpoint".into());
        }
        self.record(State::Sending)?;
        let mut digest = TransferDigest::default();
        let mut last_progress_report: Option<std::time::Instant> = None;
        while digest.bytes() < self.receipt.offer.size {
            let offset = digest.bytes();
            let n = (self.receipt.offer.size - offset).min(PREFERRED_CHUNK_BYTES as u64) as usize;
            let mut source = self.source.take().ok_or(CHANGED)?;
            let (returned, bytes) = tokio::task::spawn_blocking(move || {
                let mut bytes = vec![0; n];
                source.read_exact(&mut bytes).map_err(describe)?;
                Ok::<_, String>((source, bytes))
            }).await.map_err(describe)??;
            self.source = Some(returned);
            digest.update(&bytes).map_err(describe)?;
            // The durable original admission remains pending. Crash or unknown
            // write never resumes or retransmits this transfer.
            self.write(TransferFrame::Chunk { offset, bytes }).await?;
            if !matches!(self.read_frame().await?, TransferFrame::Checkpoint { next_offset } if next_offset == digest.bytes()) {
                return Err("Unexpected durable checkpoint".into());
            }
            self.receipt.acknowledged = digest.bytes();
            // The receiver has already durably checkpointed these bytes. Publish
            // live progress to the retained observer, not another disk phase.
            // First ACK is immediate; high-rate transfers need at most 5
            // intermediate observations per second. Final phases still persist.
            if let Some(report) = &self.report {
                let now = std::time::Instant::now();
                if progress_report_due(last_progress_report, now) {
                    report(PublicReceipt::from(&self.receipt));
                    last_progress_report = Some(now);
                }
            }
        }
        digest.verify(&self.receipt.offer).map_err(describe)?;
        self.record(State::FinishDispatched)?;
        self.write(TransferFrame::Finish).await?;
        if !matches!(self.read_frame().await?, TransferFrame::Complete) {
            return Err("No original receiver save receipt".into());
        }
        self.route_current().await?;
        self.record(State::ReceiverSaved)?;
        self.client.verify_retirement(&self.receipt.scope,&self.receipt.registration,&self.receipt.request.device,self.receipt.request.peer_added_at).await?;
        operation_driver::settle_transfer(&self.journal, &self.client, &self.receipt.scope,
            &self.receipt.offer.id).await?;
        self.retire_stage()?;
        self.record(State::Completed)
    }
    fn retire_stage(&mut self) -> Result<(), String> {
        let Some(source) = self.source.take() else { return Ok(()); };
        if !self.staged_on_disk { drop(source); return Ok(()); }
        let original = source.metadata().map_err(describe)?;
        let path = self.receipt_root.join("source.stage");
        let named = fs::symlink_metadata(&path).map_err(describe)?;
        if !named.is_file() || named.dev() != original.dev() ||
            named.ino() != original.ino() || named.nlink() != 1 {
            return Err("Original private stage changed; cleanup retained".into());
        }
        drop(source);
        fs::remove_file(path).map_err(describe)?;
        history_storage::sync_directory(&self.receipt_root)
    }
    /// Only the actual retained original actor may stop its operation. A local
    /// retirement receipt is not evidence of remote rollback or absent save.
    async fn stop_original(&mut self) -> Result<(), String> {
        if !self.stop.load(Ordering::Acquire) || self.receipt.status != State::Unresolved {
            return Err(UNKNOWN.into());
        }
        self.client.verify_retirement(&self.receipt.scope,&self.receipt.registration,&self.receipt.request.device,self.receipt.request.peer_added_at).await?;
        operation_driver::settle_transfer(&self.journal, &self.client,
            &self.receipt.scope, &self.receipt.offer.id).await?;
        self.record(State::LocalStopped)
    }
    /// No retry entry. One original owner; all uncertain effects remain debt.
    async fn run(&mut self) -> Result<(), String> {
        if self.receipt.status != State::Prepared { return Err(UNKNOWN.into()); }
        match self.transfer().await {
            Ok(()) => Ok(()),
            Err(e) => {
                // Don't infer cancellation or settlement from a timeout, provider
                // replacement, missing operation or lost receiver response.
                if self.receipt.status != State::ReceiverSaved {
                    let _ = self.record(State::Unresolved);
                }
                let _ = self.retire_stage();
                Err(e)
            }
        }
    }
}

/// In-memory intermediate observations are independent of durable phase writes.
/// First checkpoint is always visible; subsequent updates have a 200 ms floor.
fn progress_report_due(last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last.is_none_or(|last| now.duration_since(last) >= Duration::from_millis(200))
}

/// Only local owner status metadata; no endpoint token, source location or
/// claimed remote installation. ReceiverSaved plus local debt is distinct.
#[derive(Serialize)]
pub struct PublicReceipt {
    pub offer_id: String,
    pub account: String,
    pub device: String,
    pub size: u64,
    pub sha256: String,
    pub acknowledged: u64,
    pub status: &'static str,
}
impl From<&Receipt> for PublicReceipt {
    fn from(receipt: &Receipt) -> Self {
        Self {
            offer_id: receipt.offer.id.clone(), account: receipt.request.account.clone(),
            device: receipt.request.device.clone(), size: receipt.offer.size,
            sha256: receipt.offer.sha256.clone(), acknowledged: receipt.acknowledged,
            status: match receipt.status {
                State::Prepared => "prepared",
                State::AwaitingAcceptance => "awaiting_acceptance",
                State::Sending => "sending",
                State::FinishDispatched => "finish_dispatched",
                State::ReceiverSaved => "receiver_saved_cleanup_pending",
                State::Completed => "completed",
                State::LocalStopped => "local_stopped_remote_unconfirmed",
                State::Unresolved => "unresolved",
            },
        }
    }
}

/// Resolve the actual existing owner endpoint under the current private
/// Unix-account boundary. No caller-supplied endpoint or registry app ID.
async fn original_endpoint(reviewed_client: &Client) -> Result<(centeral_sdk::Endpoint, Client), String> {
    let path = centeral_sdk::default_endpoint_path();
    let endpoint_file = OpenOptions::new().read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path).map_err(|_| CHANGED.to_owned())?;
    let meta = endpoint_file.metadata().map_err(|_| CHANGED.to_owned())?;
    if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.nlink() != 1 ||
        meta.uid() != rustix::process::geteuid().as_raw() || meta.len() > 4096 {
        return Err(CHANGED.into());
    }
    let mut bytes = Vec::new();
    endpoint_file.take(4097).read_to_end(&mut bytes).map_err(|_| CHANGED.to_owned())?;
    if bytes.len() > 4096 { return Err(CHANGED.into()); }
    let endpoint: centeral_sdk::Endpoint = serde_json::from_slice(&bytes).map_err(|_| CHANGED.to_owned())?;
    if endpoint.port == 0 || !valid_id(&endpoint.token) { return Err(CHANGED.into()); }
    let check = Client::connect_to_endpoint(APP_ID, endpoint.clone()).await.map_err(|_| CHANGED.to_owned())?;
    if !check.shares_pinned_provider_generation(reviewed_client) { return Err(CHANGED.into()); }
    Ok((endpoint, check))
}
pub(crate) fn review_id(owner: &str, account: &str, peer: &str, peer_added_at: u64,
             registration: &AppRegistrationBinding) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let encoded = serde_json::to_vec(&(owner, account, peer, peer_added_at, registration)).map_err(describe)?;
    let mut hash = Sha256::new();
    hash.update(b"centeral-native-one-off-file-review-v1\0");
    hash.update(encoded);
    Ok(hex::encode(hash.finalize()))
}
async fn reviewed_registration(reviewed_client: &Client, account: &str)
    -> Result<(centeral_sdk::Endpoint, AppRegistrationBinding), String> {
    let (endpoint, client) = original_endpoint(reviewed_client).await?;
    let registration = client.app_registration_binding().await.map_err(describe)?
        .ok_or("Centeral file-transfer registration unavailable")?;
    registration.validate_for(APP_ID).map_err(describe)?;
    if registration.account_public_key != account ||
        !registration.app.protocols.iter().any(|p| p == PROTOCOL) { return Err(CHANGED.into()); }
    Ok((endpoint, registration))
}
/// Read-only exact native review observation for a selected own-account device.
/// NOT a permission grant, credential, or proof of a user's click. The caller
/// must retain this observation only after its explicit reviewed selection.
pub async fn file_sender_review(reviewed_client: &Client, owner: &str,
    account: &str, peer: &str, peer_added_at: u64) -> Result<String, String> {
    let (_, registration) = reviewed_registration(reviewed_client, account).await?;
    review_id(owner, account, peer, peer_added_at, &registration)
}

/// Local owner same-user process boundary: the trusted Centeral account helper
/// supplies its actual current pinned Provider, after checking explicit roster
/// review. The source is an already-open regular descriptor, not a path or URL.
/// No caller supplies a Provider endpoint, context directory, or app ID.
pub async fn send_reviewed_descriptor(
    reviewed_client: &Client, owner: &str, expected_review: &str,
    account: String, peer: String, peer_added_at: u64, offer_id: String,
    name: String, size: u64, sha256: String, source: File,
    report: impl Fn(PublicReceipt) + Send + Sync + 'static,
) -> Result<(), String> {
    let (endpoint, registration) = reviewed_registration(reviewed_client, &account).await?;
    if review_id(owner, &account, &peer, peer_added_at, &registration)? != expected_review {
        return Err(CHANGED.into());
    }
    let dirs = directories::BaseDirs::new().ok_or(CHANGED)?;
    let context = Context { account_id: account.clone(), generation: 1,
        endpoint, config_dir: dirs.config_dir().join("centeral") };
    let stop = Arc::new(AtomicBool::new(false));
    let request = Request { offer_id, account, device: peer, peer_added_at, name, size, sha256 };
    // Ctrl-C is an explicit cancellation request from the process owner. Do
    // not abort the actor; retain original operation and join any outstanding
    // local IO before reporting. Local cleanup cannot prove remote rollback.
    let signal_stop = stop.clone();
    let signal = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_stop.store(true, Ordering::Release);
        }
    });
    let mut broker = match Broker::prepare(context, request, source, registration, stop.clone()).await {
        Ok(broker) => broker,
        Err(error) => { signal.abort(); return Err(error); }
    };
    broker.observe(Arc::new(report));
    let result = broker.run().await;
    signal.abort(); // only the idle signal listener; never the transfer actor
    broker.finish_retained(result).await
}

/// In-process provider actor entry: one reviewed peer, original durable
/// journal, exact offer and already-owned source descriptor. All authority
/// and the private config root are supplied by the typed local owner, never
/// by a client frame. No self-Client or independent worker process.
pub(crate) async fn run_native_direct_file<A: DirectFileApi>(
    api:A,reservation:NativeAdmissionReservation,source:File,
    stop:Arc<AtomicBool>, report:Arc<dyn Fn(PublicReceipt)+Send+Sync>,
)->Result<(),String>{
    let record=reservation.record.clone();
    let mut failure=PreparationFailure::new(ControlFileFailureReason::OwnerChanged);
    let mut actor=match Broker::prepare_verified_with_api(api,&reservation.root,record.scope,record.request,record.offer,
        source,record.registration,stop.clone(),Some(&reservation),&mut failure).await{
        Ok(actor)=>actor,
        Err(error)=>{
            if stop.load(Ordering::Acquire){failure.reason=ControlFileFailureReason::Cancelled;}
            // Keep the same history lock inside the joined storage worker.
            let marker=tokio::task::spawn_blocking(move||reservation.record_failure(failure)).await.map_err(describe)?;
            marker.map_err(|marker|format!("{error}; original nonadmission marker: {marker}"))?;
            return Err(error);
        }
    };
    drop(reservation); // actor retains the same Arc<File> account lock
    actor.observe(report);
    let result=actor.run().await;
    actor.finish_retained(result).await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use centeral_sdk::{file_transfer::TransferBinding, file_transfer_storage::FileReceiver};

    #[test]
    fn retained_progress_cadence_is_immediate_then_rate_limited_without_sleep() {
        let start = std::time::Instant::now();
        let elapsed = |ms| start + Duration::from_millis(ms);
        assert!(progress_report_due(None, start));
        assert!(!progress_report_due(Some(start), elapsed(0)));
        assert!(!progress_report_due(Some(start), elapsed(199)));
        assert!(progress_report_due(Some(start), elapsed(200)));
        assert!(!progress_report_due(Some(elapsed(200)), elapsed(399)));
        assert!(progress_report_due(Some(elapsed(200)), elapsed(400)));
        assert!(progress_report_due(Some(elapsed(400)), elapsed(1200)));
    }

    use crate::service::loopback_goodput::{GoodputSide, OwnedGoodputPair};

    pub(crate) async fn receive_one(client: &Client, root: PathBuf, account: String,
                         expected_sender: String, bytes: Vec<u8>) -> Result<(), String> {
        let mut after = 0;
        let session = 'outer: loop {
            for row in client.wait_events(after, 64, Duration::from_millis(250)).await.map_err(describe)? {
                after = row.sequence;
                if let Event::SessionRequested(s) = row.event {
                    if s.protocol == PROTOCOL && s.owner_app == APP_ID { break 'outer s; }
                }
            }
        };
        let peer = client.session_peer(&session.id).await.map_err(describe)?;
        assert_eq!(peer.device_id, expected_sender);
        let binding = TransferBinding::for_incoming_session(APP_ID.into(), account, &peer,
            TransferOffer::from_metadata(&session.metadata).map_err(describe)?).map_err(describe)?;
        let mut digest = TransferDigest::default();
        digest.update(&bytes).map_err(describe)?;
        digest.verify(&binding.offer).map_err(describe)?;
        // Actual receiver has not accepted yet. Confirm no data before exact
        // synthetic review of this offer and exclusive owned destination.
        for row in client.wait_events(after, 64, Duration::from_millis(150)).await.map_err(describe)? {
            after = row.sequence;
            assert!(!matches!(row.event, Event::SessionData { session_id, .. } if session_id == session.id));
        }
        let mut receiver = FileReceiver::create(&root, binding).map_err(describe)?;
        receiver.accept().map_err(describe)?;
        client.accept_session(&session.id).await.map_err(describe)?;
        let guard = client.session_write_context(&session.id).await.map_err(describe)?;
        let send = |frame: TransferFrame| {
            let client = &client;
            let guard = guard.clone();
            async move { client.session_write_if_current(guard, frame.encode()?).await }
        };
        send(TransferFrame::Checkpoint { next_offset: 0 }).await.map_err(describe)?;
        let mut decoder = TransferFrameDecoder::default();
        loop {
            for row in client.wait_events(after, 64, Duration::from_millis(250)).await.map_err(describe)? {
                after = row.sequence;
                if let Event::SessionData { session_id, payload } = row.event {
                    if session_id != session.id { continue; }
                    for frame in decoder.push(&payload).map_err(describe)? {
                        match frame {
                            TransferFrame::Chunk { offset, bytes } => {
                                let next_offset = receiver.write_chunk(offset, &bytes).map_err(describe)?;
                                send(TransferFrame::Checkpoint { next_offset }).await.map_err(describe)?;
                            }
                            TransferFrame::Finish => {
                                receiver.finish().map_err(describe)?;
                                let path = receiver.commit("received.bin").map_err(describe)?;
                                assert_eq!(fs::read(path).map_err(describe)?, bytes);
                                send(TransferFrame::Complete).await.map_err(describe)?;
                                return Ok(());
                            }
                            _ => return Err("Unexpected sender frame".into()),
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn native_reservation_records_exact_durable_nonadmission_without_prepared() {
        let root=std::env::temp_dir().join(format!("centeral-nonadmission-test-{:032x}",rand::random::<u128>()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let scope=Scope{account_id:"a".repeat(64),device_id:"b".repeat(64),endpoint_marker:"c".repeat(64)};
        let registration=AppRegistrationBinding{account_public_key:scope.account_id.clone(),provider_instance:"d".repeat(32),
            app:centeral_sdk::protocol::AppRecord{id:APP_ID.into(),display_name:"Owned fixture".into(),protocols:vec![PROTOCOL.into()]},registration_revision:"owned".into()};
        let offer=TransferOffer::new("owned.bin".into(),4,"e".repeat(64)).unwrap();let peer="f".repeat(64);
        registration.validate_for(APP_ID).unwrap();
        let mut invalid=registration.clone();invalid.provider_instance="d".repeat(64);
        let rejected=NativeAdmissionReservation::reserve(&root,scope.clone(),peer.clone(),7,invalid,offer.clone())
            .err().expect("invalid Provider instance must be rejected");
        assert!(rejected.contains("invalid account or Provider instance identity"));
        assert!(fs::read_dir(&root).unwrap().next().is_none(),"invalid binding must not create history or receipt");
        let reservation=NativeAdmissionReservation::reserve(&root,scope.clone(),peer.clone(),7,registration.clone(),offer.clone()).unwrap();
        let exact=reservation.receipt_root.clone();
        assert!(read_exact_nonadmission(&exact,&scope.account_id,&peer,7,&offer.id,&scope.device_id).is_err());
        assert!(NativeAdmissionReservation::reserve(&root,scope.clone(),peer.clone(),7,registration.clone(),offer.clone()).is_err());
        reservation.record_failure(PreparationFailure{reason:ControlFileFailureReason::LanesUnavailable,
            capacity:Some(AdmissionCapacity{pending:4,exhausted:0,free:0})}).unwrap();
        drop(reservation); // a fresh process reads only the exact durable marker
        let failure=read_exact_nonadmission(&exact,&scope.account_id,&peer,7,&offer.id,&scope.device_id).unwrap();
        assert_eq!(failure.reason,ControlFileFailureReason::LanesUnavailable);
        assert_eq!((failure.pending,failure.exhausted,failure.free),(4,0,0));
        assert_eq!((failure.offer_id,failure.sha256),(offer.id.clone(),offer.sha256.clone()));
        assert!(read_exact_status(&exact,&scope.account_id,&peer,7,&offer.id,&scope.device_id).is_err());
        assert!(read_exact_nonadmission(&exact,&scope.account_id,&peer,8,&offer.id,&scope.device_id).is_err());
        assert!(NativeAdmissionReservation::reserve(&root,scope.clone(),peer.clone(),7,registration,offer.clone()).is_err());
        // Contradictory partial phase never authorizes nonadmission.
        fs::write(exact.join("00000000000000000000.json"),b"partial").unwrap();
        assert!(read_exact_nonadmission(&exact,&scope.account_id,&peer,7,&offer.id,&scope.device_id).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn terminal_debt_uses_actual_terminal_record_not_projected_unresolved() {
        let root=std::env::temp_dir().join(format!("centeral-terminal-debt-test-{:032x}",rand::random::<u128>()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let scope=Scope{account_id:"a".repeat(64),device_id:"b".repeat(64),endpoint_marker:"c".repeat(64)};
        let registration=AppRegistrationBinding{account_public_key:scope.account_id.clone(),provider_instance:"d".repeat(32),
            app:centeral_sdk::protocol::AppRecord{id:APP_ID.into(),display_name:"Owned fixture".into(),protocols:vec![PROTOCOL.into()]},registration_revision:"owned".into()};
        let offer=TransferOffer::new("owned.bin".into(),4,"e".repeat(64)).unwrap();let peer="f".repeat(64);
        let request=Request{offer_id:offer.id.clone(),account:scope.account_id.clone(),device:peer.clone(),peer_added_at:7,
            name:offer.file_name.clone(),size:offer.size,sha256:offer.sha256.clone()};
        registration.validate_for(APP_ID).unwrap();
        let journal=Journal::open(root.clone(),scope.clone()).await.unwrap();
        let intent=journal.begin(offer.id.clone(),Target::Device{device_id:peer.clone()},offer.metadata().unwrap(),scope.clone()).await.unwrap();
        let directory=root.join("exact");fs::DirBuilder::new().mode(0o700).create(&directory).unwrap();
        let mut receipt=Receipt{request,offer:offer.clone(),scope:scope.clone(),registration:registration.clone(),status:State::Prepared,acknowledged:0};
        append(&directory,0,&receipt).unwrap();
        assert_eq!(read_exact_status(&directory,&scope.account_id,&peer,7,&offer.id,&scope.device_id).unwrap().status,"unresolved");
        let read=||read_exact_receipt(&directory,&scope.account_id,&peer,7,&offer.id,&scope.device_id).unwrap();
        assert!(RetirementDebt::from_exact(read(),&intent,&scope,&registration).is_err());
        receipt.status=State::Unresolved;append(&directory,1,&receipt).unwrap();
        assert!(RetirementDebt::from_exact(read(),&intent,&scope,&registration).is_ok());
        let mut wrong=scope.clone();wrong.device_id="0".repeat(64);
        assert!(RetirementDebt::from_exact(read(),&intent,&wrong,&registration).is_err());
        let mut wrong_registration=registration.clone();wrong_registration.registration_revision="changed".into();
        assert!(RetirementDebt::from_exact(read(),&intent,&scope,&wrong_registration).is_err());
        let mut wrong_intent=intent.clone();wrong_intent.metadata.clear();
        assert!(RetirementDebt::from_exact(read(),&wrong_intent,&scope,&registration).is_err());
        assert_eq!(read().status,State::Unresolved);
        drop(journal);fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_observation_changes_on_original_owner_or_incarnation_change() {
        let account = "a".repeat(64);
        let device = "b".repeat(64);
        let actual = AppRegistrationBinding { account_public_key: account.clone(),
            provider_instance: "c".repeat(32),
            app: centeral_sdk::protocol::AppRecord { id: APP_ID.into(),
                display_name: "Centeral file transfers".into(), protocols: vec![PROTOCOL.into()] },
            registration_revision: "original".into() };
        actual.validate_for(APP_ID).unwrap();
        let initial = review_id("reviewed-roster", &account, &device, 10, &actual).unwrap();
        assert_ne!(initial, review_id("replacement-roster", &account, &device, 10, &actual).unwrap());
        assert_ne!(initial, review_id("reviewed-roster", &account, &device, 11, &actual).unwrap());
        let mut replacement = actual.clone(); replacement.registration_revision = "changed".into();
        assert_ne!(initial, review_id("reviewed-roster", &account, &device, 10, &replacement).unwrap());
        replacement = actual.clone(); replacement.provider_instance = "d".repeat(32);
        replacement.validate_for(APP_ID).unwrap();
        assert_ne!(initial, review_id("reviewed-roster", &account, &device, 10, &replacement).unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn selected_descriptor_stages_exact_digest_and_does_not_reopen_replaced_path() {
        let root = std::env::temp_dir().join(format!("centeral-owned-stage-test-{:032x}", rand::random::<u128>()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let original_path = root.join("selected.bin");
        let bytes = b"exact explicitly selected synthetic bytes";
        fs::write(&original_path, bytes).unwrap();
        let source = File::open(&original_path).unwrap();
        let mut digest = TransferDigest::default(); digest.update(bytes).unwrap();
        let offer = TransferOffer::new("selected.bin".into(), bytes.len() as u64, digest.sha256()).unwrap();
        let stage = root.join("stage");
        fs::DirBuilder::new().mode(0o700).create(&stage).unwrap();
        fs::rename(&original_path, root.join("old.bin")).unwrap();
        fs::write(&original_path, vec![0x55; bytes.len()]).unwrap();
        let (mut staged, on_disk) = stage_file(source, stage.clone(), offer.clone(), Arc::new(AtomicBool::new(false))).await.unwrap();
        assert!(on_disk);
        fs::write(root.join("old.bin"), vec![0x42; bytes.len()]).unwrap();
        let mut actual = Vec::new(); staged.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, bytes);
        let wrong = root.join("wrong"); fs::DirBuilder::new().mode(0o700).create(&wrong).unwrap();
        assert!(stage_file(File::open(&original_path).unwrap(), wrong.clone(), offer,
            Arc::new(AtomicBool::new(false))).await.is_err());
        assert!(!wrong.join("source.stage").exists());
        drop(staged);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn genuinely_sealed_source_needs_no_disk_stage() {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
        let root = std::env::temp_dir().join(format!("centeral-sealed-source-test-{:032x}", rand::random::<u128>()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let fd = memfd_create("centeral-synthetic", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        let mut file = File::from(fd);
        let data = b"already immutable synthetic descriptor";
        file.write_all(data).unwrap();
        fcntl_add_seals(&file, SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL).unwrap();
        let mut digest = TransferDigest::default(); digest.update(data).unwrap();
        let offer = TransferOffer::new("immutable.bin".into(), data.len() as u64, digest.sha256()).unwrap();
        let (mut original, on_disk) = stage_file(file, root.clone(), offer, Arc::new(AtomicBool::new(false))).await.unwrap();
        assert!(!on_disk);
        assert!(!root.join("source.stage").exists());
        let mut actual = Vec::new(); original.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, data);
        fs::remove_dir(root).unwrap();
    }

    /// Actual SDK actor exercise invoked only by the enrolled own-account
    /// SharingHistoryPair test. Endpoints belong to its real native servers.
    pub(crate) async fn exercise_enrolled_pair(root: PathBuf, left: GoodputSide, right: GoodputSide)
        -> Result<(),String> {
            assert_eq!(left.account_id, right.account_id);
            assert_ne!(left.device_id, right.device_id);
            let source_client = Client::connect_to_endpoint(APP_ID, left.endpoint.clone()).await.map_err(describe)?;
            let receiver_client = Client::connect_to_endpoint(APP_ID, right.endpoint.clone()).await.map_err(describe)?;
            // Each actual sibling owns its own local built-in app registration.
            // CM13 FileTransferProvider.register and the old desktop Engine do
            // this explicitly. Do not assume remote local registration appears
            // by account replication; no production registration is changed.
            receiver_client.register_app("Centeral file transfers", vec![PROTOCOL.into()]).await.map_err(describe)?;
            source_client.register_app("Centeral file transfers", vec![PROTOCOL.into()]).await.map_err(describe)?;
            for client in [&source_client, &receiver_client] {
                let registration = client.app_registration_binding().await.map_err(describe)?.ok_or(CHANGED)?;
                assert_eq!(registration.app.id, APP_ID);
                assert_eq!(registration.app.protocols, vec![PROTOCOL.to_owned()]);
            }
            let peer = source_client.devices().await.map_err(describe)?.into_iter()
                .find(|d| d.id == right.device_id && !d.current && !d.revoked).ok_or(CHANGED)?;
            let bytes = (0..70_001).map(|n| (n % 251) as u8).collect::<Vec<_>>();
            let mut digest = TransferDigest::default(); digest.update(&bytes).map_err(describe)?;
            let source_path = root.join("synthetic-source.bin");
            fs::write(&source_path, &bytes).map_err(describe)?;
            let dst = root.join("reviewed-destination");
            fs::create_dir(&dst).map_err(describe)?;
            let context = Context { account_id:left.account_id.clone(), generation:1,
                endpoint:left.endpoint, config_dir: root.join("sender") };
            let request = Request { offer_id:hex::encode(rand::random::<[u8;16]>()),
                account:left.account_id.clone(), device:right.device_id,
                peer_added_at:peer.added_at, name:"synthetic.bin".into(), size:bytes.len() as u64, sha256:digest.sha256() };
            let stop = Arc::new(AtomicBool::new(false));
            let registration = source_client.app_registration_binding().await.map_err(describe)?.ok_or(CHANGED)?;
            // Real Provider registration and roster must be checked before
            // creating a local operation journal or staged source.
            let wrong = Request { device: "0".repeat(64), ..request.clone() };
            assert!(Broker::prepare(context.clone(), wrong, File::open(&source_path).map_err(describe)?,
                registration.clone(), Arc::new(AtomicBool::new(false))).await.is_err());
            let mut stale = registration.clone();
            stale.registration_revision.push_str("-different");
            assert!(Broker::prepare(context.clone(), request.clone(), File::open(&source_path).map_err(describe)?,
                stale, Arc::new(AtomicBool::new(false))).await.is_err());
            assert!(!context.config_dir.join("file-transfers").exists());
            assert_eq!(source_client.app_registration_binding().await.map_err(describe)?.as_ref(), Some(&registration));
            let mut actor = Broker::prepare(context.clone(), request.clone(), File::open(&source_path).map_err(describe)?,
                registration.clone(), stop.clone()).await?;
            assert_eq!(actor.status().status, State::Prepared);
            let original = actor.status();
            assert_eq!(read_exact_status(&actor.receipt_root, &request.account, &request.device,
                request.peer_added_at, &original.offer.id, &original.scope.device_id)?.status, "unresolved");
            let observed = Arc::new(std::sync::Mutex::new(Vec::<PublicReceipt>::new()));
            let captured = observed.clone();
            actor.observe(Arc::new(move |receipt| captured.lock().unwrap().push(receipt)));
            let (sender, receiver) = tokio::join!(
                actor.run(),
                async {
                    let result = tokio::time::timeout(Duration::from_secs(45),
                        receive_one(&receiver_client, dst, right.account_id.clone(), left.device_id.clone(), bytes))
                        .await.map_err(describe).and_then(|result| result);
                    if result.is_err() { stop.store(true, Ordering::Release); }
                    result
                }
            );
            sender?; receiver?;
            {
                let reports = observed.lock().unwrap();
                let first = reports.iter().find(|r| r.status == "sending" && r.acknowledged > 0)
                    .expect("first durable receiver ACK must be observable before completion");
                assert_eq!(first.acknowledged, PREFERRED_CHUNK_BYTES as u64);
                assert!(reports.windows(2).all(|rows| rows[0].acknowledged <= rows[1].acknowledged));
                let last = reports.last().unwrap();
                assert_eq!((last.status, last.acknowledged), ("completed", 70_001));
            }
            assert_eq!(actor.status().status, State::Completed);
            assert!(!actor.journal.has_pending().await?);
            assert!(actor.run().await.is_err());
            assert_eq!(read_exact_status(&actor.receipt_root, &request.account, &request.device,
                request.peer_added_at, &original.offer.id, &original.scope.device_id)?.status, "completed");
            assert!(read_exact_status(&actor.receipt_root, &request.account, &request.device,
                request.peer_added_at + 1, &original.offer.id, &original.scope.device_id).is_err());
            let original_root = actor.receipt_root.clone();
            let original_receipt = fs::read(original_root.join("00000000000000000000.json")).map_err(describe)?;
            let journal_path = context.config_dir.join("file-transfers").join(&request.account).join("operations/state.json");
            let original_journal = fs::read(&journal_path).map_err(describe)?;
            let original_entries = fs::read_dir(&original_root).map_err(describe)?.count();
            assert_eq!(original_entries, 6, "progress must not add durable phase records");
            drop(actor);
            assert_eq!(request.offer_id, original.offer.id);
            let duplicate = Broker::prepare(context.clone(),request.clone(),
                File::open(&source_path).map_err(describe)?,registration.clone(),
                Arc::new(AtomicBool::new(false))).await;
            assert!(duplicate.is_err());
            assert_eq!(fs::read(original_root.join("00000000000000000000.json")).map_err(describe)?,original_receipt);
            assert_eq!(fs::read(&journal_path).map_err(describe)?,original_journal);
            assert_eq!(fs::read_dir(&original_root).map_err(describe)?.count(),original_entries);
            assert!(!original_root.join("source.stage").exists());
            assert_eq!(read_exact_status(&original_root,&request.account,&request.device,
                request.peer_added_at,&request.offer_id,&original.scope.device_id)?.status,"completed");
            assert!(read_exact_status(&original_root,&"f".repeat(64),&request.device,
                request.peer_added_at,&request.offer_id,&original.scope.device_id).is_err());

            // Separate explicit synthetic original, same actual pair; no
            // receiver acceptance and no payload. Cancel only this actor.
            let stop = Arc::new(AtomicBool::new(false));
            let request = Request { offer_id:hex::encode(rand::random::<[u8;16]>()), ..request };
            let mut cancelled = Broker::prepare(context, request.clone(), File::open(&source_path).map_err(describe)?,
                registration, stop.clone()).await?;
            let original = cancelled.status();
            let id = original.offer.id.clone();
            let wait_requested = async {
                let result = tokio::time::timeout(Duration::from_secs(15), async {
                    let mut after = 0;
                    let session = 'offer: loop {
                        for row in receiver_client.wait_events(after, 64, Duration::from_millis(250)).await.map_err(describe)? {
                            after = row.sequence;
                            if let Event::SessionRequested(session) = row.event {
                                if TransferOffer::from_metadata(&session.metadata).is_ok_and(|o| o.id == id) {
                                    break 'offer session;
                                }
                            }
                        }
                    };
                    assert_eq!(session.status, SessionStatus::Requested);
                    for row in receiver_client.wait_events(after, 64, Duration::from_millis(150)).await.map_err(describe)? {
                        assert!(!matches!(row.event, Event::SessionData { session_id, .. } if session_id == session.id));
                    }
                    Ok::<_,String>(session.id)
                }).await.map_err(describe).and_then(|result| result);
                stop.store(true, Ordering::Release);
                result
            };
            let (send, incoming) = tokio::join!(cancelled.run(), wait_requested);
            assert!(send.is_err());
            let session = incoming?;
            assert_eq!(cancelled.status().status, State::Unresolved);
            assert_eq!(read_exact_status(&cancelled.receipt_root, &request.account, &request.device,
                request.peer_added_at, &original.offer.id, &original.scope.device_id)?.status, "unresolved");
            cancelled.stop_original().await?;
            assert!(!cancelled.journal.has_pending().await?);
            assert_eq!(read_exact_status(&cancelled.receipt_root, &request.account, &request.device,
                request.peer_added_at, &original.offer.id, &original.scope.device_id)?.status, "local_stopped_remote_unconfirmed");
            assert!(cancelled.run().await.is_err());
            assert!(cancelled.stop_original().await.is_err());
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if receiver_client.current_session(&session).await.map_err(describe)?
                        .is_some_and(|row| row.status == SessionStatus::Closed) { break; }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Ok::<(),String>(())
            }).await.map_err(describe)??;
            Ok(())
    }

    /// Reproduce the earlier real two-account fixture as the intentional
    /// negative. Both apps registered, but the peer is not in the own roster.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "actual encrypted external-account rejection fixture"]
    async fn native_direct_sender_rejects_connected_other_account_before_stage_or_offer() {
        let mut pair = OwnedGoodputPair::new().unwrap();
        let root = pair.root().to_path_buf();
        let result = async {
            pair.setup().await?;
            let left = pair.side(0)?;
            let right = pair.side(1)?;
            assert_ne!(left.account_id, right.account_id);
            let sender = pair.client(0, APP_ID).await?;
            let receiver = pair.client(1, APP_ID).await?;
            for client in [&sender,&receiver] {
                client.register_app("Centeral file transfers",vec![PROTOCOL.into()]).await.map_err(describe)?;
            }
            let registration = sender.app_registration_binding().await.map_err(describe)?.ok_or(CHANGED)?;
            let data = b"private synthetic cross account denied";
            let file = root.join("cross-account.bin");
            fs::write(&file,data).map_err(describe)?;
            let mut digest = TransferDigest::default(); digest.update(data).map_err(describe)?;
            let context = Context { account_id:left.account_id.clone(), generation:1,
                endpoint:left.endpoint, config_dir: root.join("cross-denied") };
            let request = Request { offer_id:hex::encode(rand::random::<[u8;16]>()),
                account:left.account_id, device:right.device_id,
                peer_added_at:0,name:"synthetic.bin".into(),size:data.len() as u64,sha256:digest.sha256() };
            assert!(Broker::prepare(context.clone(),request,File::open(file).map_err(describe)?,
                registration.clone(),Arc::new(AtomicBool::new(false))).await.is_err());
            assert!(!context.config_dir.join("file-transfers").exists());
            assert_eq!(sender.app_registration_binding().await.map_err(describe)?.as_ref(),Some(&registration));
            for client in [&sender,&receiver] {
                let events = client.poll_events(0,64).await.map_err(describe)?;
                assert!(!events.iter().any(|row| matches!(&row.event,
                    Event::SessionRequested(_) | Event::SessionData { .. })));
            }
            Ok::<(),String>(())
        }.await;
        let cleanup = pair.cleanup().await;
        result.unwrap();
        cleanup.unwrap();
    }

}

/// Read only the exact known original offer receipt, never list other files or
/// try to resume an operation. The local owner helper performs the same actual
/// roster review; a current owner mismatch does not adopt old receipts.
pub async fn original_status(
    reviewed_client: &Client, account: &str, peer: &str, peer_added_at: u64, offer_id: &str,
) -> Result<PublicReceipt, String> {
    if !valid_id(account) || !valid_id(peer) || offer_id.len() != 32 ||
        !offer_id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) ||
        reviewed_client.identity().await.map_err(describe)?.0 != account {
        return Err(CHANGED.into());
    }
    let devices = reviewed_client.devices().await.map_err(describe)?;
    let current = devices.iter().filter(|d| d.current && !d.revoked).collect::<Vec<_>>();
    if current.len() != 1 || !devices.iter().any(|d| !d.current && !d.revoked &&
        d.id == peer && d.added_at == peer_added_at) { return Err(CHANGED.into()); }
    let dirs = directories::BaseDirs::new().ok_or(CHANGED)?;
    let root = dirs.config_dir().join("centeral/file-transfers").join(account)
        .join("direct-receipts").join(offer_id);
    read_exact_status(&root, account, peer, peer_added_at, offer_id, &current[0].id)
}

pub(crate) fn read_exact_status(root: &Path, account: &str, peer: &str, peer_added_at: u64,
    offer_id: &str, local_device: &str) -> Result<PublicReceipt, String> {
    let mut row=read_exact_receipt(root,account,peer,peer_added_at,offer_id,local_device)?;
    // A projected unresolved status is NOT proof of a terminal worker record.
    if matches!(row.status, State::Prepared | State::AwaitingAcceptance |
        State::Sending | State::FinishDispatched) { row.status=State::Unresolved; }
    Ok(PublicReceipt::from(&row))
}
fn read_exact_receipt(root:&Path,account:&str,peer:&str,peer_added_at:u64,offer_id:&str,local_device:&str)
    ->Result<Receipt,String>{
    let uid = rustix::process::geteuid().as_raw();
    // Reject replaced/disallowed final directory or record. This isn't a
    // protection against a malicious process already running as the same UID.
    let meta = fs::symlink_metadata(&root).map_err(|_| UNKNOWN.to_owned())?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(UNKNOWN.into());
    }
    let mut previous: Option<Receipt> = None;
    // There are at most six normal phase records, plus one unresolved/cleanup
    // outcome. Strict bounded scan of only this original offer's numbered files.
    for seq in 0..=8u64 {
        let path = root.join(format!("{seq:020}.json"));
        let file = match OpenOptions::new().read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32).open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return Err(UNKNOWN.into()),
        };
        let meta = file.metadata().map_err(|_| UNKNOWN.to_owned())?;
        if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 ||
            meta.nlink() != 1 || meta.len() > 32 * 1024 { return Err(UNKNOWN.into()); }
        let mut bytes = Vec::new();
        file.take(32*1024+1).read_to_end(&mut bytes).map_err(|_| UNKNOWN.to_owned())?;
        if bytes.len() > 32*1024 { return Err(UNKNOWN.into()); }
        let row: Receipt = serde_json::from_slice(&bytes).map_err(|_| UNKNOWN.to_owned())?;
        if row.request.account != account || row.request.device != peer || row.request.peer_added_at != peer_added_at || row.request.offer_id != offer_id || row.offer.id != offer_id ||
            row.offer.validate().is_err() || row.acknowledged > row.offer.size ||
            row.scope.account_id != account || row.scope.device_id != local_device ||
            previous.as_ref().is_some_and(|prior| prior.request != row.request ||
                prior.offer != row.offer || prior.scope != row.scope || prior.registration != row.registration ||
                prior.acknowledged > row.acknowledged) {
            return Err(UNKNOWN.into());
        }
        if seq == 0 && row.status != State::Prepared { return Err(UNKNOWN.into()); }
        if let Some(prior) = &previous {
            if !matches!((prior.status, row.status),
                (State::Prepared, State::AwaitingAcceptance | State::Unresolved) |
                (State::AwaitingAcceptance, State::Sending | State::Unresolved) |
                (State::Sending, State::FinishDispatched | State::Unresolved) |
                (State::FinishDispatched, State::ReceiverSaved | State::Unresolved) |
                (State::ReceiverSaved, State::Completed) |
                (State::Unresolved, State::LocalStopped)) {
                return Err(UNKNOWN.into());
            }
        }
        if row.offer.file_name != row.request.name || row.offer.size != row.request.size ||
            row.offer.sha256 != row.request.sha256 ||
            matches!(row.status, State::ReceiverSaved | State::Completed) && row.acknowledged != row.offer.size {
            return Err(UNKNOWN.into());
        }
        previous = Some(row);
    }
    previous.ok_or_else(||UNKNOWN.to_owned())
}
