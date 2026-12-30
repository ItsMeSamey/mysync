//! Owned bounded live receipt checks using the existing authenticated
//! inventory query/reply. Pending obligations are already in ServiceState
//! before cancellable fanout; this worker retains no payloads or idle timer.
use super::*;
use resource_debt_owner::Context;
use resource_inventory::{Entry,Proof,ReplayError};

const MAX_JOBS:usize=128;
const MAX_PER_PEER:usize=32;
const MAX_METADATA_BYTES:usize=2*1024*1024;
const SEND_DEADLINE:std::time::Duration=std::time::Duration::from_secs(60);
#[derive(Clone,Debug,PartialEq,Eq,Hash)]
pub(super) struct JobKey {peer:[u8;32],generation:u64,group_id:String,mutation_id:String}
pub(super) struct Job {pub(super) key:JobKey,pub(super) context:Context,pub(super) resource:Arc<ResourceRecord>,pub(super) entry:Entry,metadata_bytes:usize,due:tokio::time::Instant}
impl Job {
    pub(super) fn new(context:Context,group_id:&str,resource:Arc<ResourceRecord>,mutation_id:&str,entry:Entry)->Option<Self>{
        let target=context.target();
        let key=JobKey{peer:target.peer,generation:target.generation,group_id:group_id.into(),mutation_id:mutation_id.into()};
        let metadata_bytes=resource.metadata.iter().try_fold(512usize,|n,(k,v)|n.checked_add(k.len())?.checked_add(v.len()))?
            .checked_add(resource.key.app_id.len())?.checked_add(resource.key.resource_id.len())?.checked_add(resource.display_name.len())?
            .checked_add(resource.public_key.len())?.checked_add(group_id.len())?.checked_add(mutation_id.len())?
            .checked_add(serde_json::to_vec(&entry).ok()?.len())?;
        Some(Self{key,context,resource,entry,metadata_bytes,due:tokio::time::Instant::now()+SEND_DEADLINE})
    }
}
impl JobKey {
    pub(super) fn group_id(&self)->&str{&self.group_id}
    pub(super) fn mutation_id(&self)->&str{&self.mutation_id}
}
#[derive(Default)]
struct State {jobs:HashMap<JobKey,Job>,running:bool,bytes:usize,active:Option<([u8;32],usize)>}
#[derive(Default)]
pub(super) struct Tracker {state:std::sync::Mutex<State>,changed:Notify}
struct WorkerGuard<'a>{tracker:&'a Tracker,finished:bool}
impl Drop for WorkerGuard<'_>{fn drop(&mut self){if !self.finished{
    // Abort/panic cannot strand the volatile worker slot. Durable pending
    // obligations were written before fanout and survive this cleanup.
    let mut s=self.tracker.state.lock().unwrap_or_else(|e|e.into_inner());s.jobs.clear();s.active=None;s.bytes=0;s.running=false;
}}}
impl Tracker {
    /// Returns whether the caller must start the one owned worker. Overflow
    /// preserves existing durable scope debt and falls back to full inventory.
    pub(super) fn insert(&self,job:Job)->Result<bool,()> {
        let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());
        if s.jobs.contains_key(&job.key)||s.jobs.len()+usize::from(s.active.is_some())>=MAX_JOBS||s.jobs.keys().filter(|k|k.peer==job.key.peer).count()+usize::from(s.active.is_some_and(|(peer,_)|peer==job.key.peer))>=MAX_PER_PEER
            ||s.bytes.checked_add(job.metadata_bytes).is_none_or(|n|n>MAX_METADATA_BYTES){return Err(())}
        s.bytes+=job.metadata_bytes;s.jobs.insert(job.key.clone(),job);let start=!s.running;s.running=true;
        drop(s);self.changed.notify_one();Ok(start)
    }
    pub(super) fn ready(&self,key:&JobKey)->bool{
        let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());let Some(job)=s.jobs.get_mut(key)else{return false};job.due=tokio::time::Instant::now();
        drop(s);self.changed.notify_one();true
    }
    pub(super) fn cancel(&self,key:&JobKey){let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());if let Some(job)=s.jobs.remove(key){s.bytes-=job.metadata_bytes;}drop(s);self.changed.notify_one();}
    pub(super) fn worker_unavailable(&self){let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());s.jobs.clear();s.bytes=s.active.map_or(0,|(_,bytes)|bytes);s.running=false;}
    async fn run(&self,service:CenteralService){
        let mut guard=WorkerGuard{tracker:self,finished:false};
        loop{
            let notified=self.changed.notified();tokio::pin!(notified);
            let (job,deadline,done)={let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());
                let earliest=s.jobs.iter().min_by_key(|(_,job)|job.due).map(|(key,job)|(key.clone(),job.due));
                match earliest{
                    Some((key,due))if due<=tokio::time::Instant::now()=>{let job=s.jobs.remove(&key).expect("owned pending receipt");s.active=Some((job.key.peer,job.metadata_bytes));(Some(job),None,false)}
                    Some((_,due))=>(None,Some(due),false),None=>{s.running=false;(None,None,true)}
                }};
            if done{guard.finished=true;return}
            if let Some(job)=job{service.process_live_receipt(job).await;
                let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());if let Some((_,bytes))=s.active.take(){s.bytes-=bytes;}continue}
            if let Some(deadline)=deadline{tokio::select!{_=&mut notified=>{},_=tokio::time::sleep_until(deadline)=>{}}}
        }
    }
}
impl CenteralService {
    pub(super) fn spawn_live_receipt_worker(&self)->bool{
        let tracker=self.live_receipt_tracker.clone();let service=self.clone();
        self.relay_tasks.spawn(async move{tracker.run(service).await})
    }
    async fn process_live_receipt(&self,job:Job){
        let target=job.context.target().clone();
        if !self.exclusive_live_current(&job.context,job.key.group_id(),&job.resource,job.key.mutation_id()).await {
            self.reopen_live_debt_context(&job.context,job.key.group_id(),&job.resource).await;return
        }
        let mut replay=self.clone();replay.peer_replay_target=Some(target.clone());
        let proof=replay.query_live_receipt(target.peer,job.key.group_id(),&job.resource,job.entry).await;
        match proof{
            Ok(Proof::Have)=>{
                if !replay.clear_verified_live(&job.context,job.key.group_id(),&job.resource,job.key.mutation_id()).await {
                    replay.reopen_live_debt_context(&job.context,job.key.group_id(),&job.resource).await;
                }
            }
            Ok(Proof::Need)|Err(ReplayError::Transient(_))=>{
                let _=replay.record_resource_failure(&job.context,resource_recovery_debt::Reason::CommitUncertain).await;
                replay.reopen_live_debt_context(&job.context,job.key.group_id(),&job.resource).await;
            }
            Ok(Proof::Conflict)|Err(ReplayError::Conflict(_))=>{let _=replay.record_resource_failure(&job.context,resource_recovery_debt::Reason::Conflict).await;}
            Ok(Proof::Deferred)|Err(ReplayError::Deferred(_))=>{let _=replay.record_resource_failure(&job.context,resource_recovery_debt::Reason::SemanticDeferred).await;}
            Err(ReplayError::Retired|ReplayError::Incompatible)=>{} // durable pending remains for next exact authorized generation
        }
    }
}
