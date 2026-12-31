//! One existing durable transfer actor per account history lock. Request
//! sockets never own the transfer: closing a caller stream cannot cancel it.
use super::*;
use crate::service::desktop_own_data_identity::{DesktopPeerLease, DesktopSocket};
use centeral_sdk::{
    control_file_exchange::{ControlFileAction, ControlFileMetadataCommand,ControlFileFailureReason},
    file_transfer::TransferOffer,
    resource_exchange::{self, Reply},
};
use std::{fs::File, sync::Mutex as StdMutex};
use tokio::task::JoinHandle;

#[derive(Default)]
struct Progress {
    receipt: Option<ControlFileReceipt>,
    cancelled: bool,
    poisoned: bool,
}
impl Progress {
    fn observe(&mut self, raw: direct_file_sender::PublicReceipt, owner: &ControlReviewedFileOwner,
        offer: &TransferOffer) {
        let valid = typed_control_file_receipt(raw).and_then(|receipt| {
            if receipt.account != owner.account || receipt.device != owner.peer
                || receipt.offer_id != offer.id || receipt.size != offer.size
                || receipt.sha256 != offer.sha256
                || self.receipt.as_ref().map_or(receipt.phase!=ControlFilePhase::Prepared,
                    |before|receipt.validate_next(before).is_err()) {
                return Err("Original Control file receipt changed".into());
            }
            ControlFileObservation::Retained{offer_id:offer.id.clone(), cancellation_requested:false,
                cancellation_dispatched:false, receipt:Some(receipt.clone())}.validate().map_err(str::to_owned)?;
            Ok(receipt)
        });
        match valid {
            Ok(receipt) if !self.poisoned => self.receipt=Some(receipt),
            _ => self.poisoned=true,
        }
    }
    fn cancellable(&self) -> bool {
        !self.poisoned && !self.cancelled && self.receipt.as_ref().is_some_and(|receipt|
            matches!(receipt.phase,ControlFilePhase::Prepared|ControlFilePhase::AwaitingAcceptance|
                ControlFilePhase::Sending|ControlFilePhase::FinishDispatched|ControlFilePhase::Unresolved))
    }
}
struct Entry {
    owner: ControlReviewedFileOwner,
    offer: TransferOffer,
    origin: DesktopPeerLease,
    generation:String,
    stop: Arc<AtomicBool>,
    progress: Arc<StdMutex<Progress>>,
    worker: JoinHandle<Result<(),String>>,
}
impl Entry {
    fn matches(&self,account:&str,local:&str,selection:&ControlFileSelection,offer:&str)->bool {
        self.owner.account==account && self.owner.local==local && self.owner.owner==selection.owner
            && self.owner.peer==selection.device && self.offer.id==offer
    }
    fn observation(&self)->Result<ControlFileObservation,String>{
        let progress=self.progress.lock().map_err(|_|"Original Control file observation unavailable")?;
        if progress.poisoned{return Err("Original Control file receipt changed".into());}
        Ok(ControlFileObservation::Retained{offer_id:self.offer.id.clone(),
            cancellation_requested:progress.cancelled,cancellation_dispatched:progress.cancelled,
            receipt:progress.receipt.clone()})
    }
}
#[derive(Default)]
pub(in crate::service) struct Registry {
    closed:AtomicBool,
    slot:tokio::sync::Mutex<Option<Entry>>,
    active_stop:StdMutex<Option<Arc<AtomicBool>>>,
}
impl Registry {
    fn check_open(&self)->Result<(),String>{
        if self.closed.load(Ordering::Acquire){Err("Original Control file actor admission closed".into())}else{Ok(())}
    }
    // Only retire a genuinely finished task. A false receipt is never
    // fabricated from JoinHandle completion or errors.
    async fn reap(&self,slot:&mut Option<Entry>)->Result<(),String>{
        if slot.as_ref().is_some_and(|entry|entry.worker.is_finished()){
            let entry=slot.take().expect("finished retained entry");
            if let Ok(mut active)=self.active_stop.lock(){*active=None;}
            match entry.worker.await {
                Ok(Ok(()))=>{},
                Ok(Err(_))=>{
                    // The worker durably records exact nonadmission before
                    // Prepared, or its normal phase receipt after Prepared.
                    // Status reads that original record below; if persistence
                    // itself failed, no false durable result is manufactured.
                }
                Err(_)=>{
                    self.closed.store(true,Ordering::Release);
                    return Err("Original Control file actor join failed".into());
                }
            }
        }
        Ok(())
    }
    pub(in crate::service) fn request_stop(&self){
        self.closed.store(true,Ordering::Release);
        if let Ok(active)=self.active_stop.lock(){
            if let Some(stop)=active.as_ref(){stop.store(true,Ordering::Release);}
        }
    }
    pub(in crate::service) async fn shutdown(&self)->Result<(),String>{
        self.request_stop();
        let mut slot=self.slot.lock().await;
        if let Some(entry)=slot.take(){
            entry.stop.store(true,Ordering::Release);
            let _worker_result=entry.worker.await.map_err(|_|"Original Control file actor join failed")?;
            if let Ok(mut active)=self.active_stop.lock(){*active=None;}
        }
        Ok(())
    }
    async fn status(&self,service:&CenteralService,snapshot:ControlFileSnapshot,selection:&ControlFileSelection,
        offer:&str,private_config:&Path,io:&mut DesktopSocket)->Result<ControlFileObservation,String>{
        snapshot.selected(selection)?;
        let mut slot=self.slot.lock().await;
        self.check_open()?;self.reap(&mut slot).await?;
        if let Some(entry)=slot.as_ref().filter(|entry|entry.offer.id==offer){
            if !entry.matches(&snapshot.account,&snapshot.local,selection,offer)
                || snapshot.provider_generation.as_deref()!=Some(entry.generation.as_str()){
                return Err("Original Control file observation owner changed".into());
            }
            control_file_live(io)?;
            return entry.observation();
        }
        // Keep registry reservation while reading exact durable status. No
        // new actor for this offer may interleave before verified observation.
        snapshot.durable_status_after_retirement(service,selection,offer,private_config,io).await
    }
    async fn cancel(&self,service:&CenteralService,snapshot:ControlFileSnapshot,selection:&ControlFileSelection,
        offer:&str,io:&mut DesktopSocket)->Result<Reply,String>{
        snapshot.selected(selection)?;
        let mut slot=self.slot.lock().await;
        self.check_open()?;self.reap(&mut slot).await?;
        let entry=slot.as_ref().filter(|entry|entry.matches(&snapshot.account,&snapshot.local,selection,offer))
            .ok_or("Original Control file actor is not retained")?;
        let state=service.state.lock().await;
        if !exact_current_local(service,&state,&snapshot.account,&snapshot.local)
            || snapshot.provider_generation.as_deref()!=Some(entry.generation.as_str())
            || state.session_write_generation.as_ref().and_then(|g|g.current_for(&service.provider_write_generation))!=Some(entry.generation.as_str())
            || !io.same_original_peer(&entry.origin){return Err("Original Control file cancellation owner changed".into());}
        let mut progress=entry.progress.lock().map_err(|_|"Original Control file observation unavailable")?;
        control_file_live(io)?;
        if !progress.cancellable(){return Err("Original Control file cancellation unavailable".into());}
        progress.cancelled=true;
        entry.stop.store(true,Ordering::Release);
        Ok(Reply::Applied)
    }
    async fn start(&self,service:&CenteralService,owner:ControlReviewedFileOwner,offer:TransferOffer,
        generation:String,private_config:PathBuf,source:File,io:&mut DesktopSocket)->Result<Reply,String>{
        let mut slot=self.slot.lock().await;
        self.check_open()?;self.reap(&mut slot).await?;
        if slot.is_some(){return Err("Original Control file actor already retained".into());}
        // Reject an already consumed durable correlation before reservation.
        // The existing broker still checks again under its original account
        // history lock; this pre-check does not authorize a missing receipt.
        let receipt_root=private_config.join("file-transfers").join(&owner.account).join("direct-receipts").join(&offer.id);
        match std::fs::symlink_metadata(receipt_root){
            Ok(_)=>return Err("Original transfer attempt already exists; observe its exact status".into()),
            Err(error) if error.kind()==std::io::ErrorKind::NotFound=>{},
            Err(_)=>return Err("Original Control file receipt unavailable".into()),
        }
        let origin=io.retain_original_peer().map_err(|_|"Original Control file process changed")?;
        let endpoint=io.endpoint_marker().to_owned();
        let retention=io.retain_endpoint();
        // Persist the exact original reservation before acknowledging the
        // worker. The history lock is transferred to that worker; no source
        // bytes or session operation are created by reservation.
        let reserve_scope=direct_file_sender::Scope{account_id:owner.account.clone(),device_id:owner.local.clone(),endpoint_marker:endpoint.clone()};
        let reserve_peer=owner.peer.clone();let reserve_incarnation=owner.peer_added_at;
        let reserve_registration=owner.registration.clone();let reserve_offer=offer.clone();
        let reservation=tokio::task::spawn_blocking(move||direct_file_sender::NativeAdmissionReservation::reserve(
            &private_config,reserve_scope,reserve_peer,reserve_incarnation,reserve_registration,reserve_offer))
            .await.map_err(|_|"Original native admission reservation worker unavailable")??;
        let state=service.state.lock().await;
        let current=owner.check_original_locked(service,&state).is_ok()
            &&state.session_write_generation.as_ref().and_then(|g|g.current_for(&service.provider_write_generation))==Some(generation.as_str());
        if !current||control_file_live(io).is_err()||self.check_open().is_err(){
            drop(state);
            let reason=if current {ControlFileFailureReason::Cancelled}else{ControlFileFailureReason::OwnerChanged};
            tokio::task::spawn_blocking(move||reservation.fail_before_worker(reason))
                .await.map_err(|_|"Original native nonadmission storage worker unavailable")??;
            return Ok(Reply::Applied); // reservation only; exact status is NotAdmitted
        }
        let stop=Arc::new(AtomicBool::new(false));
        let stop_admitted=match self.active_stop.lock(){
            Ok(mut active) if self.check_open().is_ok()=>{*active=Some(stop.clone());true},_=>false,
        };
        if !stop_admitted{
            drop(state);
            tokio::task::spawn_blocking(move||reservation.fail_before_worker(ControlFileFailureReason::Cancelled))
                .await.map_err(|_|"Original native nonadmission storage worker unavailable")??;
            return Ok(Reply::Applied);
        }
        let progress=Arc::new(StdMutex::new(Progress::default()));
        let observe=progress.clone();let observed_owner=owner.clone();let observed_offer=offer.clone();
        let report=Arc::new(move|receipt| {
            if let Ok(mut progress)=observe.lock(){progress.observe(receipt,&observed_owner,&observed_offer);}
        });
        let worker_service=service.clone();let worker_owner=owner.clone();let worker_offer=offer.clone();
        let worker_stop=stop.clone();
        let worker_generation=generation.clone();
        let worker=tokio::spawn(async move {
            let _retention=retention;
            run_native_control_file(worker_service,worker_owner,worker_offer,worker_generation,endpoint,
                reservation,source,worker_stop,report).await
        });
        *slot=Some(Entry{owner,offer,origin,generation,stop,progress,worker});
        // Only reservation of the original provider actor. Durable receipt,
        // remote acceptance and bytes are separate actual observations.
        Ok(Reply::Applied)
    }
}

fn private_config(service:&CenteralService,account:&str)->Result<PathBuf,String>{
    let base=&service.base_path;
    let accounts=base.parent().ok_or("Original Control file config unavailable")?;
    if base.file_name().and_then(|name|name.to_str())!=Some(account)
        || accounts.file_name().and_then(|name|name.to_str())!=Some("accounts"){
        return Err("Original Control file config unavailable".into());
    }
    accounts.parent().map(Path::to_path_buf).ok_or("Original Control file config unavailable".into())
}

/// Dispatcher already confirmed exact Control executable/account and mode.
/// Every command is single-use and requires exact terminal EOF before effect.
pub(in crate::service) async fn serve(
    service:CenteralService,io:&mut DesktopSocket,mode:u8,account:&str,local:&str,generation:Option<String>
)->Result<(),String>{
    let registry=service.control_file_actors.clone();
    let result=async {
        registry.check_open()?;
        let config=private_config(&service,account)?;
        match mode {
            resource_exchange::CONTROL_FILE_METADATA=>{
                let command=ControlFileMetadataCommand::read(io).map_err(str::to_owned)?;
                crate::service::desktop_resource_fd::require_eof(io).map_err(|_|"Original Control file frame invalid")?;
                let snapshot=ControlFileSnapshot::capture(&service,account,local,matches!(command,ControlFileMetadataCommand::Review(_)),io).await?;
                if snapshot.provider_generation!=generation{return Err("Original Control file provider generation changed".into());}
                let bytes=match command {
                    ControlFileMetadataCommand::Roster=>snapshot.roster().encode(local).map_err(str::to_owned)?,
                    ControlFileMetadataCommand::Review(selection)=>snapshot.review(&selection)?.review.into_bytes(),
                    ControlFileMetadataCommand::Status{selection,offer_id}=>registry.status(&service,snapshot,&selection,&offer_id,&config,io).await?.encode().map_err(str::to_owned)?,
                };
                Ok(Reply::Value(bytes))
            }
            resource_exchange::CONTROL_FILE_ACTOR=>{
                let command=ControlFileAction::read(io).map_err(str::to_owned)?;
                match command {
                    ControlFileAction::Start{selection,review,offer}=>{
                        let snapshot=ControlFileSnapshot::capture(&service,account,local,true,io).await?;
                        if snapshot.provider_generation!=generation{return Err("Original Control file provider generation changed".into());}
                        let observed=snapshot.review(&selection)?;
                        if observed.review!=review{return Err("Original Control file review changed".into());}
                        let descriptor=io.recv_control_source_fd(offer.size).map_err(|_|"Original Control source descriptor invalid")?;
                        let snapshot=ControlFileSnapshot::capture(&service,account,local,true,io).await?;
                        if snapshot.provider_generation!=generation{return Err("Original Control file provider generation changed".into());}
                        let owner=snapshot.review(&selection)?;
                        if owner.review!=review{return Err("Original Control file review changed".into());}
                        registry.start(&service,owner,offer,generation.clone().ok_or("Original Control provider generation unavailable")?,config,descriptor,io).await
                    }
                    ControlFileAction::Cancel{selection,offer_id}=>{
                        crate::service::desktop_resource_fd::require_eof(io).map_err(|_|"Original Control file frame invalid")?;
                        let snapshot=ControlFileSnapshot::capture(&service,account,local,false,io).await?;
                        if snapshot.provider_generation!=generation{return Err("Original Control file provider generation changed".into());}
                        registry.cancel(&service,snapshot,&selection,&offer_id,io).await
                    }
                }
            }
            _=>Err("Original Control file role unavailable".into()),
        }
    }.await;
    let reply=match result{Ok(reply)=>reply,Err(_)=>Reply::Rejected};
    control_file_live(io)?;
    let state=service.state.lock().await;
    if !exact_current_local(&service,&state,account,local)
        || state.session_write_generation.as_ref().and_then(|g|g.current_for(&service.provider_write_generation))!=generation.as_deref(){
        return Err("Original Control file provider generation changed".into());
    }
    drop(state);
    control_file_live(io)?;
    resource_exchange::write_reply(io,&reply).map_err(str::to_owned)
}


#[cfg(test)]
pub(super) fn exercise_retained_progress(owner:&ControlReviewedFileOwner){
    let offer=TransferOffer{id:"e".repeat(32),file_name:"owned.bin".into(),size:4,sha256:"f".repeat(64)};
    let receipt=|status,acknowledged| direct_file_sender::PublicReceipt {
        offer_id:offer.id.clone(),account:owner.account.clone(),device:owner.peer.clone(),
        size:offer.size,sha256:offer.sha256.clone(),acknowledged,status,
    };
    let mut progress=Progress::default();
    // Reservation itself is not Prepared and cannot be cancelled as if it were.
    assert!(!progress.cancellable());
    progress.observe(receipt("prepared",0),owner,&offer);
    assert!(progress.cancellable());
    progress.observe(receipt("awaiting_acceptance",0),owner,&offer);
    progress.observe(receipt("sending",0),owner,&offer);
    progress.observe(receipt("sending",1),owner,&offer);
    progress.observe(receipt("sending",2),owner,&offer);
    assert_eq!(progress.receipt.as_ref().unwrap().acknowledged,2);
    assert!(!progress.poisoned);
    assert!(progress.cancellable());
    progress.cancelled=true;
    assert!(!progress.cancellable());
    progress.observe(receipt("unresolved",2),owner,&offer);
    progress.observe(receipt("local_stopped_remote_unconfirmed",2),owner,&offer);
    assert!(!progress.poisoned);
    assert!(!progress.cancellable());
    let mut foreign=receipt("local_stopped_remote_unconfirmed",2);
    foreign.device=owner.local.clone();
    progress.observe(foreign,owner,&offer);
    assert!(progress.poisoned);
    assert!(!progress.cancellable());
    let mut missing=Progress::default();
    missing.observe(receipt("completed",4),owner,&offer);
    assert!(missing.poisoned);
    assert!(missing.receipt.is_none());
}
