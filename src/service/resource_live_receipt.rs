//! Owned bounded live receipt checks using the existing authenticated
//! inventory query/reply. Pending obligations are already in ServiceState
//! before cancellable fanout; this worker retains no payloads or idle timer.
use super::*;
use resource_debt_owner::Context;
use resource_inventory::{Entry,Proof,ReplayError};

const MAX_JOBS:usize=128;
const MAX_PER_PEER:usize=32;
// This is an admission estimate, not an allocator accounting claim. The
// independent hard count bounds include in-flight jobs. No payload retained.
const MAX_METADATA_BYTES:usize=2*1024*1024;
const MAX_JOB_METADATA_BYTES:usize=64*1024;
const MAX_ACTIVE:usize=4; // at most one outstanding proof per physical peer
const MAX_FOLDED:usize=128;
const QUIET:std::time::Duration=std::time::Duration::from_secs(2);
const MAX_FOLD:std::time::Duration=std::time::Duration::from_secs(15);
const EXCHANGE_TIMEOUT:std::time::Duration=std::time::Duration::from_secs(15);
const JOB_TIMEOUT:std::time::Duration=std::time::Duration::from_secs(20);
const REOPEN_TIMEOUT:std::time::Duration=std::time::Duration::from_secs(5);
const SEND_DEADLINE:std::time::Duration=std::time::Duration::from_secs(60);
#[derive(Clone,Debug,PartialEq,Eq,PartialOrd,Ord,Hash)]
pub(super) struct JobKey {peer:[u8;32],generation:u64,group_id:String,mutation_id:String}
pub(super) struct Job {pub(super) key:JobKey,pub(super) context:Context,pub(super) resource:Arc<ResourceRecord>,pub(super) entry:Entry,metadata_bytes:usize,due:tokio::time::Instant,expires:tokio::time::Instant}
impl Job {
    pub(super) fn new(context:Context,group_id:&str,resource:Arc<ResourceRecord>,mutation_id:&str,entry:Entry)->Option<Self>{
        let target=context.target();
        let key=JobKey{peer:target.peer,generation:target.generation,group_id:group_id.into(),mutation_id:mutation_id.into()};
        let metadata_bytes=resource.metadata.iter().try_fold(4096usize,|n,(k,v)|n.checked_add(128)?.checked_add(k.len())?.checked_add(v.len()))?
            .checked_add(resource.key.app_id.len())?.checked_add(resource.key.resource_id.len())?.checked_add(resource.display_name.len())?
            .checked_add(resource.public_key.len())?.checked_add(group_id.len().checked_mul(2)?)?.checked_add(mutation_id.len().checked_mul(2)?)?
            .checked_add(serde_json::to_vec(&entry).ok()?.len())?;
        if metadata_bytes>MAX_JOB_METADATA_BYTES{return None}
        let due=tokio::time::Instant::now()+SEND_DEADLINE;
        Some(Self{key,context,resource,entry,metadata_bytes,due,expires:due+EXCHANGE_TIMEOUT})
    }
}
impl JobKey {
    pub(super) fn group_id(&self)->&str{&self.group_id}
    pub(super) fn mutation_id(&self)->&str{&self.mutation_id}
}
#[derive(Clone,Debug,PartialEq,Eq,Hash)]
struct FoldKey{peer:[u8;32],generation:u64}
struct Folded {target:PeerReplayRequest,local:String,first:tokio::time::Instant,due:tokio::time::Instant}
impl Folded{
    fn new(target:PeerReplayRequest,local:String,now:tokio::time::Instant)->Self{
        Self{target,local,first:now,due:now+QUIET}
    }
    fn touch(&mut self,now:tokio::time::Instant){self.due=(now+QUIET).min(self.first+MAX_FOLD);}
}
struct Active{key:JobKey,bytes:usize,retired:Arc<Notify>}
fn next_receipt<'a>(active:&HashMap<[u8;32],Active>,jobs:impl Iterator<Item=(&'a JobKey,tokio::time::Instant)>)->Option<(JobKey,tokio::time::Instant)>{
    if active.len()>=MAX_ACTIVE{return None}
    jobs.filter(|(key,_)|!active.contains_key(&key.peer)).min_by(|(a,ad),(b,bd)|ad.cmp(bd).then_with(||a.cmp(b))).map(|(k,d)|(k.clone(),d))
}
#[derive(Default)]
struct State {
    jobs:HashMap<JobKey,Job>,running:bool,bytes:usize,
    // Each physical peer has at most one proof active, even across generation replacement.
    active:HashMap<[u8;32],Active>,
    folded:HashMap<FoldKey,Folded>,
}
#[derive(Default)]
pub(super) struct Tracker {state:std::sync::Mutex<State>,changed:Notify,
    #[cfg(test)] owned_fold_admissions:std::sync::atomic::AtomicU64,
    #[cfg(test)] owned_fold_dispatches:std::sync::atomic::AtomicU64,
}
struct WorkerGuard<'a>{tracker:&'a Tracker,finished:bool}
impl Drop for WorkerGuard<'_>{fn drop(&mut self){if !self.finished{
    // Abort/panic cannot strand the volatile worker slot. Durable pending
    // obligations were written before fanout and survive this cleanup.
    let mut s=self.tracker.state.lock().unwrap_or_else(|e|e.into_inner());s.jobs.clear();s.folded.clear();s.active.clear();s.bytes=0;s.running=false;
}}}
enum Work {Receipt(Job,Arc<Notify>),Folded(Folded),Wait(Option<tokio::time::Instant>),Done}
impl Tracker {
    #[cfg(test)]
    pub(super) fn owned_compact_counts(&self)->(usize,usize,usize,usize,bool){
        let s=self.state.lock().unwrap_or_else(|e|e.into_inner());
        (s.jobs.len(),s.active.len(),s.folded.len(),s.bytes,s.running)
    }

    #[cfg(test)]
    pub(super) fn owned_folded_counters(&self)->(u64,u64){
        use std::sync::atomic::Ordering::Relaxed;
        (self.owned_fold_admissions.load(Relaxed),self.owned_fold_dispatches.load(Relaxed))
    }

    /// Returns whether the caller must start the one owned coordinator. Overflow
    /// preserves existing durable scope debt and falls back to full inventory.
    pub(super) fn insert(&self,job:Job)->Result<bool,()> {
        let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());
        if s.jobs.contains_key(&job.key)||s.active.get(&job.key.peer).is_some_and(|a|a.key==job.key)||s.jobs.len()+s.active.len()>=MAX_JOBS||s.jobs.keys().filter(|k|k.peer==job.key.peer).count()+usize::from(s.active.contains_key(&job.key.peer))>=MAX_PER_PEER
            ||s.bytes.checked_add(job.metadata_bytes).is_none_or(|n|n>MAX_METADATA_BYTES){return Err(())}
        s.bytes+=job.metadata_bytes;s.jobs.insert(job.key.clone(),job);let start=!s.running;s.running=true;
        drop(s);self.changed.notify_one();Ok(start)
    }
    pub(super) fn fold(&self,target:PeerReplayRequest,local:String)->Result<bool,()>{
        // One debounce per exact peer/generation, because ordinary replay
        // reconciles the peer inventory. A different account replaces old work.
        if local.len()!=64||target.account.len()!=64{return Err(())}
        let key=FoldKey{peer:target.peer,generation:target.generation};let now=tokio::time::Instant::now();
        let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());
        let new_owner=if let Some(job)=s.folded.get_mut(&key){
            if job.local==local&&job.target.account==target.account{
                // An existing quiet deadline only moves later (up to the
                // hard cap). Its already scheduled wake will reconcile the
                // new deadline; no extra task wake for each accepted body.
                job.touch(now);false
            }else{*job=Folded::new(target,local,now);true}
        }else{
            if s.folded.len()>=MAX_FOLDED{return Err(())}
            s.folded.insert(key,Folded::new(target,local,now));true
        };
        let start=!s.running;s.running=true;drop(s);
        #[cfg(test)] self.owned_fold_admissions.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
        if start||new_owner{self.changed.notify_one();}
        Ok(start)
    }
    pub(super) fn ready(&self,key:&JobKey)->bool{
        let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());let Some(job)=s.jobs.get_mut(key)else{return false};job.due=tokio::time::Instant::now();
        drop(s);self.changed.notify_one();true
    }
    pub(super) fn cancel(&self,key:&JobKey){let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());if let Some(job)=s.jobs.remove(key){s.bytes-=job.metadata_bytes;}drop(s);self.changed.notify_one();}
    pub(super) fn retire(&self,peer:[u8;32],generation:u64){
        let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());
        let mut removed=0;
        s.jobs.retain(|k,v|{let keep=k.peer!=peer||k.generation!=generation;if !keep{removed+=v.metadata_bytes;}keep});
        s.bytes-=removed;s.folded.remove(&FoldKey{peer,generation});
        if let Some(active)=s.active.get(&peer){if active.key.generation==generation{active.retired.notify_one();}}
        drop(s);self.changed.notify_one();
    }
    pub(super) fn worker_unavailable(&self){let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());s.jobs.clear();s.folded.clear();s.bytes=s.active.values().map(|a|a.bytes).sum();s.running=false;}
    fn next(&self,now:tokio::time::Instant)->Work{
        let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());
        let folded=s.folded.iter().min_by_key(|(_,job)|job.due).map(|(k,j)|(k.clone(),j.due));
        if let Some((key,due))=&folded{if *due<=now{
            #[cfg(test)] self.owned_fold_dispatches.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
            return Work::Folded(s.folded.remove(key).expect("owned debounce"))
        }}
        let receipt=next_receipt(&s.active,s.jobs.iter().map(|(key,job)|(key,job.due)));
        if let Some((key,due))=&receipt{if *due<=now{
            let job=s.jobs.remove(key).expect("owned pending receipt");
            let retired=Arc::new(Notify::new());
            s.active.insert(job.key.peer,Active{key:job.key.clone(),bytes:job.metadata_bytes,retired:retired.clone()});
            return Work::Receipt(job,retired)
        }}
        if s.jobs.is_empty()&&s.folded.is_empty()&&s.active.is_empty(){s.running=false;return Work::Done}
        Work::Wait([folded.map(|(_,d)|d),receipt.map(|(_,d)|d)].into_iter().flatten().min())
    }
    async fn run(&self,service:CenteralService){
        let mut guard=WorkerGuard{tracker:self,finished:false};let mut active=tokio::task::JoinSet::new();
        loop{
            let notified=self.changed.notified();tokio::pin!(notified);
            match self.next(tokio::time::Instant::now()){
                Work::Done=>{guard.finished=true;return}
                Work::Receipt(job,retired)=>{
                    let peer=job.key.peer;let service=service.clone();
                    active.spawn(async move{
                        tokio::select!{biased;_=retired.notified()=>{},_=service.process_live_receipt(job)=>{}}
                        peer
                    });
                    continue
                }
                Work::Folded(job)=>{
                    let _=tokio::time::timeout(REOPEN_TIMEOUT,service.reopen_folded_live_target(job.target,&job.local)).await;
                    continue
                }
                Work::Wait(deadline)=>{
                    tokio::select!{
                        _=&mut notified=>{},
                        _=async{if let Some(deadline)=deadline{tokio::time::sleep_until(deadline).await}else{std::future::pending::<()>().await}}=>{},
                        result=active.join_next(),if !active.is_empty()=>{
                            let Some(Ok(peer))=result else{return}; // guard retires volatile work; durable debt survives
                            let mut s=self.state.lock().unwrap_or_else(|e|e.into_inner());
                            if let Some(active)=s.active.remove(&peer){s.bytes-=active.bytes;}
                        }
                    }
                }
            }
        }
    }
}
impl CenteralService {
    pub(super) fn spawn_live_receipt_worker(&self)->bool{
        let tracker=self.live_receipt_tracker.clone();let mut service=self.clone();
        // One shared background owner may be started from an incoming
        // replica, local write, or prior replay. Never inherit that transient
        // connection generation; each queued job binds its own exact target.
        service.peer_event_generation=None;service.peer_replay_target=None;
        self.relay_tasks.spawn(async move{tracker.run(service).await})
    }
    async fn process_live_receipt(&self,job:Job){
        // Includes local exact-ticket/authority checks and the clear lock;
        // cancellation or expiry cannot drop the already persisted obligation.
        if tokio::time::timeout(JOB_TIMEOUT,self.process_live_receipt_inner(&job)).await.is_err(){
            let _=tokio::time::timeout(REOPEN_TIMEOUT,self.reopen_live_debt_context(&job.context,job.key.group_id(),&job.resource,false)).await;
        }
    }
    async fn process_live_receipt_inner(&self,job:&Job){
        let target=job.context.target().clone();
        if tokio::time::Instant::now()>=job.expires {
            self.reopen_live_debt_context(&job.context,job.key.group_id(),&job.resource,false).await;return
        }
        if !self.exclusive_live_current(&job.context,job.key.group_id(),&job.resource,job.key.mutation_id()).await {
            self.reopen_live_debt_context(&job.context,job.key.group_id(),&job.resource,true).await;return
        }
        let mut replay=self.clone();replay.peer_replay_target=Some(target.clone());
        // The entire exchange includes transport backpressure, not only the
        // inner reply timer. No payload or receiver state lock is retained.
        let proof=tokio::time::timeout(EXCHANGE_TIMEOUT,replay.query_live_receipt(target.peer,job.key.group_id(),&job.resource,job.entry.clone())).await
            .unwrap_or_else(|_|Err(ReplayError::Transient("live receipt exchange timed out".into())));
        match proof{
            Ok(Proof::Have)=>{
                if !replay.clear_verified_live(&job.context,job.key.group_id(),&job.resource,job.key.mutation_id()).await {
                    replay.reopen_live_debt_context(&job.context,job.key.group_id(),&job.resource,true).await;
                }
            }
            Ok(Proof::Need)|Err(ReplayError::Transient(_))=>{
                let _=replay.record_resource_failure(&job.context,resource_recovery_debt::Reason::CommitUncertain).await;
                replay.reopen_live_debt_context(&job.context,job.key.group_id(),&job.resource,false).await;
            }
            Ok(Proof::Conflict)|Err(ReplayError::Conflict(_))=>{let _=replay.record_resource_failure(&job.context,resource_recovery_debt::Reason::Conflict).await;}
            Ok(Proof::Deferred)|Err(ReplayError::Deferred(_))=>{let _=replay.record_resource_failure(&job.context,resource_recovery_debt::Reason::SemanticDeferred).await;}
            Err(ReplayError::Retired|ReplayError::Incompatible)=>{} // durable pending remains for next exact authorized generation
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    fn target(peer:u8,generation:u64)->PeerReplayRequest{PeerReplayRequest{peer:[peer;32],generation,account:"11".repeat(32),sessions:false}}
    #[test]
    fn actual_events_fold_one_peer_and_hard_deadline_never_slides(){
        let t=Tracker::default();let local="22".repeat(32);
        assert_eq!(t.fold(target(1,7),local.clone()),Ok(true));
        for _ in 0..1000 { assert_eq!(t.fold(target(1,7),local.clone()),Ok(false)); }
        let mut s=t.state.lock().unwrap();assert_eq!(s.folded.len(),1);
        let job=s.folded.values_mut().next().unwrap();
        let first=job.first;
        for second in 1..=20{job.touch(first+std::time::Duration::from_secs(second));}
        assert_eq!(job.due,first+MAX_FOLD);drop(s);
        assert!(matches!(t.next(first+MAX_FOLD),Work::Folded(_)));
        assert!(matches!(t.next(first+MAX_FOLD),Work::Done));
    }
    #[tokio::test]
    async fn folded_burst_does_not_wake_worker_per_touch_but_new_route_does(){
        let t=Tracker::default();let local="22".repeat(32);
        assert_eq!(t.fold(target(1,7),local.clone()),Ok(true));
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1),t.changed.notified()).await.is_ok());
        for _ in 0..1000{assert_eq!(t.fold(target(1,7),local.clone()),Ok(false));}
        assert!(tokio::time::timeout(std::time::Duration::from_millis(1),t.changed.notified()).await.is_err());
        assert_eq!(t.fold(target(2,7),local.clone()),Ok(false));
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1),t.changed.notified()).await.is_ok());
        // Two exact pending obligations, still no unbounded queue or wake.
        assert_eq!(t.state.lock().unwrap().folded.len(),2);
    }
    #[test]
    fn blocked_peer_never_takes_all_proof_slots(){
        let now=tokio::time::Instant::now();
        let key=|peer:u8,mutation:u8|JobKey{peer:[peer;32],generation:1,group_id:String::new(),mutation_id:mutation.to_string()};
        let mut active=HashMap::new();
        active.insert([1;32],Active{key:key(1,0),bytes:1,retired:Arc::new(Notify::new())});
        let rows=[(key(1,1),now),(key(1,2),now),(key(2,1),now+QUIET),(key(3,1),now+QUIET)];
        assert_eq!(next_receipt(&active,rows.iter().map(|(k,d)|(k,*d))).unwrap().0.peer,[2;32]);
        for peer in 2..=4{active.insert([peer;32],Active{key:key(peer,0),bytes:1,retired:Arc::new(Notify::new())});}
        assert!(next_receipt(&active,rows.iter().map(|(k,d)|(k,*d))).is_none());
    }
    #[test]
    fn retire_exact_generation_and_no_idle_worker(){
        let t=Tracker::default();let local="22".repeat(32);
        assert_eq!(t.fold(target(1,7),local.clone()),Ok(true));assert_eq!(t.fold(target(1,8),local),Ok(false));
        t.retire([1;32],7);let now=tokio::time::Instant::now();
        assert!(matches!(t.next(now+MAX_FOLD),Work::Folded(j) if j.target.generation==8));
        assert!(matches!(t.next(now+MAX_FOLD),Work::Done));
    }
}
