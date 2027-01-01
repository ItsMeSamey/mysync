//! Bounded, generation-scoped receiver proof for reconnect resources.
//! Never treat transport progress or a sender watermark as durable coverage.
use super::*;

pub(super) const MAX_ENTRIES: usize = 16;
// Independent local actor batch; backend also enforces its exact byte cap.
const LOCAL_SCAN_ROWS:u32=256;
const MAX_QUERY_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub(super) enum Proof { Need, Have, Conflict, Deferred }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Scope {
    key: ResourceKey,
    owner: String,
    fingerprint: String,
    kind: ResourceKind,
}
impl Scope {
    pub(super) fn fingerprint(resource:&ResourceRecord)->Result<String,String> {
        serde_json::to_vec(resource).map(|b|digest(&b)).map_err(|e|e.to_string())
    }
    fn valid(&self)->bool {
        self.kind!=ResourceKind::OwnedOperationFeed&&validate_app_id(&self.key.app_id)&&validate_resource_id(&self.key.resource_id)
            &&validate_public_key(&self.owner).is_ok()&&valid_digest(&self.fingerprint)
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(rename_all="snake_case")]
pub(super) enum SummaryMode { StrictHistory, KvWinners, LogicalHistory }
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
pub(super) struct Summary {mode:SummaryMode,count:u64,digest:String}
impl Summary {
    fn valid(&self,kind:ResourceKind)->bool {
        self.count>0&&valid_digest(&self.digest)&&match self.mode {
            SummaryMode::StrictHistory=>kind==ResourceKind::AppendOnlyLog,
            SummaryMode::KvWinners=>kind==ResourceKind::KeyValue&&self.count<=256,
            SummaryMode::LogicalHistory=>kind==ResourceKind::AppendOnlyLog,
        }
    }
}
struct SummaryHash {hash:Sha256,mode:SummaryMode,count:u64,mutation_clock:u64,kv_clock:u64}
impl SummaryHash {
    fn new(scope:&Scope,mode:SummaryMode)->Result<Self,ReplayError>{
        let mut hash=Sha256::new();
        hash.update(b"mysync.resource-inventory.summary.v1\0");
        let scope=serde_json::to_vec(scope).map_err(|e|e.to_string())?;
        hash.update((scope.len() as u64).to_be_bytes());hash.update(&scope);
        hash.update([match mode{SummaryMode::StrictHistory=>0,SummaryMode::KvWinners=>1,SummaryMode::LogicalHistory=>return Err("logical summary uses compact index domain".into())}]);
        Ok(Self{hash,mode,count:0,mutation_clock:0,kv_clock:0})
    }
    fn row(&mut self,kind:ResourceKind,id:&str,payload:&[u8])->Result<(),ReplayError>{
        if !matches!(kind,ResourceKind::KeyValue|ResourceKind::AppendOnlyLog){return Err("core summary kind mismatch".into())}
        self.hash.update(b"row\0");self.hash.update((id.len() as u64).to_be_bytes());self.hash.update(id.as_bytes());
        self.hash.update((payload.len() as u64).to_be_bytes());self.hash.update(Sha256::digest(payload));
        let seq=mutation_sequence(id).unwrap_or(0);self.mutation_clock=self.mutation_clock.max(seq);
        let kv=if kind==ResourceKind::KeyValue {kv_read_metadata::decode(payload).map_err(|e|e.to_string())?.revision.counter}else{0};
        self.kv_clock=self.kv_clock.max(kv);
        self.hash.update(seq.to_be_bytes());self.hash.update(kv.to_be_bytes());
        self.count=self.count.checked_add(1).ok_or("resource summary count overflow")?;
        Ok(())
    }
    fn finish(mut self,mutation_clock:u64,kv_clock:u64)->Option<Summary>{
        if self.count==0||mutation_clock<self.mutation_clock||kv_clock<self.kv_clock{return None}
        self.hash.update(b"end\0");self.hash.update(self.count.to_be_bytes());
        self.hash.update(self.mutation_clock.to_be_bytes());self.hash.update(self.kv_clock.to_be_bytes());
        Some(Summary{mode:self.mode,count:self.count,digest:hex::encode(self.hash.finalize())})
    }
}
pub(super) type KvWinner=(centeral_core::kv::Revision,String,Vec<u8>);

#[derive(Debug)]
pub(super) enum ReplayError { Retired, Incompatible, Transient(String), Deferred(String), Conflict(String) }
impl From<String> for ReplayError {fn from(value:String)->Self{Self::Deferred(value)}}
impl From<&str> for ReplayError {fn from(value:&str)->Self{Self::Deferred(value.into())}}
impl std::fmt::Display for ReplayError {fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
    match self {Self::Retired=>f.write_str("resource replay scope retired"),Self::Incompatible=>f.write_str("peer does not support durable resource inventory"),Self::Transient(v)=>write!(f,"transient resource replay: {v}"),Self::Deferred(v)=>write!(f,"deferred resource replay: {v}"),Self::Conflict(v)=>write!(f,"conflicting resource replay: {v}")}
}}
fn valid_digest(s:&str)->bool{s.len()==64&&s.bytes().all(|b|b.is_ascii_hexdigit())}

#[derive(Clone,Debug,PartialEq,Eq,PartialOrd,Ord,Serialize,Deserialize)]
pub(super) struct KvIdentity {key_digest:String,counter:u64,writer:String}
impl KvIdentity {
    fn from_payload(payload:&[u8])->Result<Self,ReplayError>{
        let op=kv_read_metadata::decode(payload).map_err(|e|e.to_string())?;
        Ok(Self{key_digest:digest(op.key.as_bytes()),counter:op.revision.counter,writer:hex::encode(op.revision.writer)})
    }
    fn valid(&self)->bool{valid_digest(&self.key_digest)&&valid_digest(&self.writer)}
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag="kind", rename_all="snake_case")]
pub(super) enum Entry {
    Core { id: String, digest: String, #[serde(default,skip_serializing_if="Option::is_none")] kv:Option<KvIdentity> },
    File { id: String, path: String, digest: Option<String> },
}

impl Entry {
    pub(super) fn from_mutation(kind:ResourceKind,id: &str, mutation: ResourceMutationRef<'_>) -> Result<Self,ReplayError> {
        Ok(match mutation {
            ResourceMutationRef::CoreBlock {block} => Self::Core {id:id.into(), digest:digest(block),kv:if kind==ResourceKind::KeyValue{Some(KvIdentity::from_payload(block)?)}else{None}},
            ResourceMutationRef::FilePut {path,bytes} => Self::File {id:id.into(),path:path.into(),digest:Some(digest(bytes))},
            ResourceMutationRef::FileDelete {path} => Self::File {id:id.into(),path:path.into(),digest:None},
        })
    }
    fn id(&self) -> &str { match self { Self::Core{id,..}|Self::File{id,..} => id } }
    fn valid(&self, key:&ResourceKey, kind:ResourceKind) -> bool {
        valid_resource_mutation_id(self.id(), &storage_id(key)) && match self {
            Self::Core{digest,kv,..} => valid_digest(digest)&&match kind{
                ResourceKind::KeyValue=>kv.as_ref().is_some_and(KvIdentity::valid),ResourceKind::AppendOnlyLog=>kv.is_none(),_=>false,
            },
            Self::File{path,digest,..} => matches!(kind,ResourceKind::Hyperdrive|ResourceKind::BlobStore)
                && path.len() <= MAX_CANONICAL_FILE_PATH_BYTES
                && canonical_file_path(path).is_ok_and(|p| p == *path)
                && digest.as_deref().is_none_or(valid_digest),
        }
    }
}
fn core_row_conflicts(entry:&Entry,actual_id:&str,actual_kv:Option<&KvIdentity>,payload:&[u8])->bool{
    let Entry::Core{id,digest:wanted,kv}=entry else{return false};
    (id==actual_id||(actual_kv.is_some()&&actual_kv==kv.as_ref()))&&digest(payload)!=*wanted
}
fn digest(bytes:&[u8])->String { hex::encode(Sha256::digest(bytes)) }

fn valid_entries(key:&ResourceKey,kind:ResourceKind, entries:&[Entry])->bool {
    !entries.is_empty() && entries.len() <= MAX_ENTRIES
        && entries.iter().all(|e|e.valid(key,kind))
}

/// Observe the actual existing registry transaction's directory barrier;
/// speculative in-memory core-ID recovery is not a durable registry clock.
struct DurabilityState { confirmed:bool, overflow:bool, recovered:BTreeMap<String,Option<u64>> }
pub(super) struct Durability(std::sync::Mutex<DurabilityState>);
impl Durability {
    pub(super) fn new(confirmed:bool)->Self{Self(std::sync::Mutex::new(DurabilityState{confirmed,overflow:false,recovered:BTreeMap::new()}))}
    pub(super) fn confirmed(&self)->bool{let d=self.0.lock().unwrap_or_else(|e|e.into_inner());d.confirmed&&!d.overflow}
    pub(super) fn registry_commit(&self,confirmed:bool){
        let mut d=self.0.lock().unwrap_or_else(|e|e.into_inner());d.confirmed=confirmed;
        if confirmed{d.recovered.clear();d.overflow=false}
    }
    pub(super) fn directory_only(&self){self.0.lock().unwrap_or_else(|e|e.into_inner()).confirmed=true;}
    pub(super) fn recover_clock(&self,storage:&str,previous:Option<u64>){
        let mut d=self.0.lock().unwrap_or_else(|e|e.into_inner());
        if !d.recovered.contains_key(storage)&&d.recovered.len()>=MAX_ACCOUNT_RESOURCES+MAX_PENDING_RESOURCE_DELETIONS{d.overflow=true;return}
        d.recovered.entry(storage.into()).or_insert(previous);
    }
    pub(super) fn clocks(&self,state:&ServiceState,storage:&str)->Option<(u64,u64)>{
        let d=self.0.lock().unwrap_or_else(|e|e.into_inner());if !d.confirmed||d.overflow{return None}
        let current=state.resource_mutation_sequences.get(storage).copied().unwrap_or(0);
        let mutation=d.recovered.get(storage).map_or(current,|prior|prior.unwrap_or(0).min(current));
        let kv=state.kv_revision_sequences.get(storage).copied().unwrap_or(0);
        Some((mutation,kv))
    }
    pub(super) fn covers(&self,state:&ServiceState,storage:&str,mutation:Option<u64>,kv:Option<u64>)->bool{
        self.clocks(state,storage).is_some_and(|(m,k)|mutation.is_none_or(|s|m>=s)&&kv.is_none_or(|s|k>=s))
    }
}

use centeral_sdk::protocol::ResourceInventoryStatus as Status;

pub(super) struct Health {
    generation:u64,
    account:String,
    status:Status,
    proof_seen:bool,
}
#[derive(Clone)]
pub(super) struct OrderedCore {
    public_key:String,
    physical_length:u64,
}

// Two full 8 MiB permits bound combined builders + resident indexes, not
// an entry-count estimate. Each cache entry is solely local immutable evidence.
struct CachedMixed {backend_key:String,resource_public_key:String,index:mixed_history_inventory::Index,_budget:tokio::sync::OwnedSemaphorePermit,touch:u64}
#[derive(Default)]
struct MixedResidents {entries:HashMap<String,CachedMixed>,overflow:HashMap<String,(String,String)>,epoch:u64,touch:u64}
pub(super) struct MixedCache {residents:std::sync::Mutex<MixedResidents>,budget:Arc<Semaphore>}
impl Default for MixedCache {
    fn default()->Self{Self{residents:std::sync::Mutex::new(MixedResidents::default()),budget:Arc::new(Semaphore::new(2*mixed_history_inventory::MAX_INDEX_BYTES))}}
}
impl MixedCache {
    pub(super) fn invalidate(&self,storage:&str){let mut r=self.residents.lock().unwrap_or_else(|e|e.into_inner());r.entries.remove(storage);r.overflow.remove(storage);}
    fn take(&self,storage:&str,backend_key:&str,resource_public_key:&str,fresh:bool)->Option<CachedMixed>{
        let mut r=self.residents.lock().unwrap_or_else(|e|e.into_inner());
        if fresh{r.overflow.remove(storage);r.entries.remove(storage);return None}
        r.entries.remove(storage).filter(|v|v.backend_key==backend_key&&v.resource_public_key==resource_public_key)
    }
    fn overflowed(&self,storage:&str,backend_key:&str,resource_public_key:&str)->bool{self.residents.lock().unwrap_or_else(|e|e.into_inner()).overflow.get(storage).is_some_and(|(local,canonical)|local==backend_key&&canonical==resource_public_key)}
    fn mark_overflow(&self,storage:&str,backend_key:&str,resource_public_key:&str){let mut r=self.residents.lock().unwrap_or_else(|e|e.into_inner());
        if r.overflow.len()>=128&&!r.overflow.contains_key(storage){r.overflow.clear()}r.overflow.insert(storage.into(),(backend_key.into(),resource_public_key.into()));}
    fn admit(&self)->Option<(tokio::sync::OwnedSemaphorePermit,u64)>{
        let mut r=self.residents.lock().unwrap_or_else(|e|e.into_inner());
        let permit=match self.budget.clone().try_acquire_many_owned(mixed_history_inventory::MAX_INDEX_BYTES as u32){
            Ok(p)=>p,Err(_)=>{let key=r.entries.iter().min_by_key(|(_,v)|v.touch).map(|(k,_)|k.clone())?;r.entries.remove(&key);
                self.budget.clone().try_acquire_many_owned(mixed_history_inventory::MAX_INDEX_BYTES as u32).ok()?}
        };
        r.epoch=r.epoch.checked_add(1)?;Some((permit,r.epoch))
    }
    fn put(&self,storage:&str,mut value:CachedMixed){let mut r=self.residents.lock().unwrap_or_else(|e|e.into_inner());
        r.touch=r.touch.saturating_add(1);value.touch=r.touch;r.overflow.remove(storage);r.entries.insert(storage.into(),value);}
}

// Aggregate unrelated resource/page outcomes without discarding committed rows.
// An exact transport retirement aborts this replay; ambiguous/storage faults
// remain deferred, while only explicitly classified transport can be retried.
pub(super) fn retain_debt(debt:&mut Option<ReplayError>, error:ReplayError)->Result<(),ReplayError>{
    // A timed-out transport page stops this attempt and reaches bounded
    // backoff, rather than timing out once per independent history page.
    if matches!(error,ReplayError::Retired|ReplayError::Transient(_)){return Err(error)}
    if debt.is_none(){*debt=Some(error)}
    Ok(())
}

impl CenteralService {
    // Read-only projection while metrics holds authenticated account/state locks.
    pub(super) fn resource_inventory_status(&self,peer:[u8;32],generation:u64,account:&str)->Option<Status>{
        match self.resource_inventory_capability.observed(&peer){
            Some((g,false)) if g==generation=>Some(Status::Incompatible),
            Some((g,true)) if g==generation=>self.resource_inventory_health.lock().unwrap_or_else(|e|e.into_inner())
                .get(&peer).filter(|h|h.generation==generation&&h.account==account).map(|h|h.status),
            _=>Some(Status::WaitingHello),
        }
    }
    pub(super) async fn set_inventory_health(&self,peer:[u8;32],generation:u64,account:&str,status:Option<Status>){
        if !self.network.as_ref().is_some_and(|n|n.is_current_generation(&peer,generation))||self.peer_account_id(peer)!=account{return}
        let changed={let mut map=self.resource_inventory_health.lock().unwrap_or_else(|e|e.into_inner());
            let old=map.get(&peer).filter(|h|h.generation==generation&&h.account==account).map(|h|h.status);
            if old==status{false}else{
                let had_proof=map.get(&peer).is_some_and(|h|h.generation==generation&&h.account==account&&h.proof_seen);
                match status {Some(status)=>{map.insert(peer,Health{generation,account:account.into(),status,proof_seen:had_proof&&status!=Status::Reconciling});},None=>{map.remove(&peer);}}
                #[cfg(all(target_os="linux",feature="desktop-provider-owner"))]
                self.desktop_status.route_changed();
                true
            }};
        // No new background event/polling. Android's existing visible-only
        // metric reads observe this; desktop watch advanced under the ledger lock.
        let _=changed;
    }
    fn note_inventory_proof(&self,peer:[u8;32],generation:u64,account:&str){
        if let Some(h)=self.resource_inventory_health.lock().unwrap_or_else(|e|e.into_inner()).get_mut(&peer)
            &&h.generation==generation&&h.account==account{h.proof_seen=true;}
    }
    pub(super) fn inventory_had_proof(&self,peer:[u8;32],generation:u64,account:&str)->bool{
        self.resource_inventory_health.lock().unwrap_or_else(|e|e.into_inner()).get(&peer)
            .is_some_and(|h|h.generation==generation&&h.account==account&&h.proof_seen)
    }
    pub(super) fn retire_inventory_health(&self,peer:[u8;32],generation:u64){
        let mut map=self.resource_inventory_health.lock().unwrap_or_else(|e|e.into_inner());
        if map.get(&peer).is_some_and(|h|h.generation==generation){map.remove(&peer);}
    }
}

impl CenteralService {
    /// Only a live, authenticated, capability-matching transport can use a proof.
    async fn inventory_route(&self, peer:[u8;32], generation:u64)->bool {
        self.network.as_ref().is_some_and(|n|n.is_current_generation(&peer,generation))
            && self.resource_inventory_capability.supports(&peer,generation)
            && self.peer_is_trusted(peer).await
    }

    async fn query_scope(&self,peer:[u8;32],group_id:&str,resource:&ResourceRecord)->Result<Scope,ReplayError>{
        if resource.kind==ResourceKind::OwnedOperationFeed{return Err(ReplayError::Retired)}
        let Some(target)=self.peer_replay_target.as_ref()else{return Err(ReplayError::Retired)};
        if target.peer!=peer||self.check_peer_replay().await.is_err(){return Err(ReplayError::Retired)}
        if !self.inventory_route(peer,target.generation).await{return Err("resource inventory unavailable: authenticated peer upgrade required".into())}
        self.check_replay_resource(group_id,resource).await?;
        if !self.resource_inventory_durability.confirmed(){return Err("local registry commit durability unresolved".into())}
        let owner={let state=self.state.lock().await;state.resource_owners.get(&resource_entity_id(&resource.key)).cloned()}
            .ok_or("local resource owner missing; reconcile metadata before inventory")?;
        Ok(Scope{key:resource.key.clone(),owner,fingerprint:Scope::fingerprint(resource)?,kind:resource.kind})
    }
    async fn scope_still_current(&self,peer:[u8;32],group_id:&str,resource:&ResourceRecord,scope:&Scope)->Result<(),ReplayError>{
        if self.query_scope(peer,group_id,resource).await?!=*scope{return Err("resource owner or identity changed during replay; reconcile metadata".into())}
        Ok(())
    }
    async fn query_resource_inventory(&self, peer:[u8;32], group_id:&str,
        resource:&ResourceRecord, scope:&Scope,entries:Vec<Entry>)->Result<Vec<Proof>,ReplayError> {
        if !valid_entries(&resource.key,resource.kind,&entries) {return Err("invalid resource inventory page".into())}
        let count=entries.len();
        let token=rand::random::<u64>();
        let frame=PeerFrame::ResourceInventoryQueryV1 {token,group_id:group_id.into(),scope:scope.clone(),entries,live_receipt:false};
        self.exchange_inventory_frame(peer,group_id,resource,scope,token,frame,count).await
    }
    pub(super) async fn query_live_receipt(&self,peer:[u8;32],group_id:&str,resource:&ResourceRecord,entry:Entry)->Result<Proof,ReplayError>{
        let Some(target)=self.peer_replay_target.as_ref()else{return Err(ReplayError::Retired)};
        if !self.live_receipt_capability.supports(&peer,target.generation){return Err(ReplayError::Incompatible)}
        let scope=self.query_scope(peer,group_id,resource).await?;
        if !valid_entries(&resource.key,resource.kind,std::slice::from_ref(&entry)){return Err("invalid live receipt descriptor".into())}
        let token=rand::random::<u64>();
        let frame=PeerFrame::ResourceInventoryQueryV1{token,group_id:group_id.into(),scope:scope.clone(),entries:vec![entry],live_receipt:true};
        let proofs=self.exchange_inventory_frame(peer,group_id,resource,&scope,token,frame,1).await?;
        if !self.live_receipt_capability.supports(&peer,target.generation){return Err(ReplayError::Retired)}
        Ok(proofs[0])
    }
    async fn exchange_inventory_frame(&self,peer:[u8;32],group_id:&str,resource:&ResourceRecord,scope:&Scope,
        token:u64,frame:PeerFrame,count:usize)->Result<Vec<Proof>,ReplayError>{
        self.scope_still_current(peer,group_id,resource,scope).await?;
        let Some(target)=self.peer_replay_target.as_ref()else{return Err(ReplayError::Retired)};
        let encoded=serde_json::to_vec(&frame).map_err(|e|e.to_string())?;
        if encoded.len()>MAX_QUERY_BYTES {return Err("resource inventory page exceeds wire budget".into())}
        let query_digest=digest(&encoded);
        let mut replies=self.resource_inventory_replies.subscribe();
        self.send_transport_bytes_to(&[peer],encoded.into()).await.map_err(ReplayError::Transient)?;
        let present=tokio::time::timeout(std::time::Duration::from_secs(12),async {
            loop {match replies.recv().await {
                Ok((p,g,t,d,present)) if (p,g,t)==(peer,target.generation,token)&&d==query_digest => break Ok(present),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break Err("resource inventory reply channel closed".to_string()),
                _=>{},
            }}
        }).await.map_err(|_|ReplayError::Transient("resource inventory reply timed out; no speculative history sent".into()))??;
        if present.len()!=count {return Err("resource inventory reply length mismatch".into())}
        self.scope_still_current(peer,group_id,resource,scope).await?;
        Ok(present)
    }
    pub(super) async fn try_resource_summary(&self,peer:[u8;32],group_id:&str,resource:&ResourceRecord,
        scope:&Scope,summary:Summary)->Result<bool,ReplayError>{
        let token=rand::random::<u64>();let mode=summary.mode;
        if mode==SummaryMode::LogicalHistory&&self.peer_replay_target.as_ref().is_none_or(|t|!self.logical_history_capability.supports(&peer,t.generation)){return Ok(false)}
        let frame=PeerFrame::ResourceInventorySummaryV1{token,group_id:group_id.into(),scope:scope.clone(),summary};
        let present=self.exchange_inventory_frame(peer,group_id,resource,scope,token,frame,1).await?;
        if mode==SummaryMode::LogicalHistory&&self.peer_replay_target.as_ref().is_none_or(|t|!self.logical_history_capability.supports(&peer,t.generation)){return Ok(false)}
        if present[0]==Proof::Have{
            if let Some(target)=&self.peer_replay_target{self.note_inventory_proof(peer,target.generation,&target.account)}
            Ok(true)
        }else if present[0]==Proof::Conflict{Err(ReplayError::Conflict("receiver summary detected contradictory immutable identity or KV revision".into()))}
        else{Ok(false)} // Any mismatch or ambiguous proof descends exact pages, never bulk send.
    }


    /// A missing row is sent once through the normal mutation path, then
    /// the ordered receiver is queried again. A send/driver ACK is not commit.
    /// An independently conflicted row never prevents repair of valid Need rows.
    pub(super) async fn reconcile_resource_page(&self, peer:[u8;32], group_id:&str,
        resource:&ResourceRecord, rows:&[(&str,ResourceMutationRef<'_>)], mut budget:Option<&mut u8>)
        ->Result<bool,ReplayError> {
        if self.check_peer_replay().await.is_err(){return Err(ReplayError::Retired)}
        if self.check_replay_resource(group_id,resource).await.is_err(){return Ok(false)}
        let scope=self.query_scope(peer,group_id,resource).await?;
        let entries=rows.iter().map(|(id,mutation)|Entry::from_mutation(resource.kind,id,*mutation)).collect::<Result<Vec<_>,_>>()?;
        // Exact physical duplicates may share one wire page. Reject conflicting
        // immutable identities before any body, and send identical missing ID once.
        let mut unique=BTreeMap::<&str,&Entry>::new();
        for entry in &entries{if unique.insert(entry.id(),entry).is_some_and(|prior|prior!=entry){return Err(ReplayError::Conflict("contradictory immutable mutation in one inventory page".into()))}}
        let mut proofs=self.query_resource_inventory(peer,group_id,resource,&scope,entries.clone()).await?;
        let mut sent=false;let mut sent_ids=BTreeSet::new();
        for ((id,mutation),proof) in rows.iter().zip(&proofs){
            if *proof!=Proof::Need||!sent_ids.insert(*id){continue}
            self.scope_still_current(peer,group_id,resource,&scope).await?;
            if let Some(budget)=budget.as_deref_mut(){self.pace_replay(peer,budget).await?;}
            self.scope_still_current(peer,group_id,resource,&scope).await?;
            if !self.send_replay_resource_mutation(peer,group_id,resource,id,*mutation).await?{return Ok(false)}
            sent=true;
        }
        if sent{
            if self.check_replay_resource(group_id,resource).await.is_err(){
                if self.check_peer_replay().await.is_err(){return Err(ReplayError::Retired)}
                return Ok(false)
            }
            proofs=self.query_resource_inventory(peer,group_id,resource,&scope,entries).await?;
        }
        if proofs.iter().all(|p|*p==Proof::Have){
            if let Some(target)=&self.peer_replay_target{self.note_inventory_proof(peer,target.generation,&target.account)}
            Ok(true)
        }else if proofs.contains(&Proof::Conflict){Err(ReplayError::Conflict("receiver has conflicting immutable resource identity or KV revision; repair required".into()))}
        else{Err("receiver did not establish durable resource coverage; recovery required".into())}
    }

    pub(super) async fn receive_resource_inventory_reply(&self,peer:[u8;32],token:u64,query_digest:String,present:Vec<Proof>) {
        if present.is_empty()||present.len()>MAX_ENTRIES||!valid_digest(&query_digest){return}
        if let Some((event_peer,generation))=self.peer_event_generation
            && event_peer==peer && self.inventory_route(peer,generation).await {
            let _=self.resource_inventory_replies.send((peer,generation,token,query_digest,present));
        }
    }

    // Same sender authority as normal incoming mutations. Unknown resource/owner
    // is Need only where ordinary application can bootstrap/repair it.
    fn inventory_scope(state:&ServiceState,sender:&str,peer:[u8;32],group_id:&str,scope:&Scope)
        ->Result<Option<ResourceRecord>,Proof> {
        if scope.kind==ResourceKind::OwnedOperationFeed{return Err(Proof::Deferred)}
        let own=linked_device_for_account(state,peer,sender);
        let role=state.groups.iter().find(|g|g.id==group_id&&g.resources.contains(&scope.key))
            .and_then(|g|g.members.iter().find(|m|m.public_key==sender)).map(|m|m.role);
        if !(own||role.is_some_and(GroupRole::can_write)) || state.pending_resource_deletions.contains(&scope.key){return Err(Proof::Deferred)}
        let can_bootstrap=(own&&scope.owner==state.local_public_key)
            ||(!own&&role==Some(GroupRole::Admin)&&scope.owner==sender);
        let Some(resource)=state.resources.iter().find(|r|r.key==scope.key) else {
            return if can_bootstrap{Ok(None)}else{Err(Proof::Deferred)};
        };
        if resource.kind!=scope.kind || Scope::fingerprint(resource).as_deref()!=Ok(scope.fingerprint.as_str())
            || (account_only_resource(resource)&&(!own||!group_id.is_empty()||scope.owner!=state.local_public_key)){
            return Err(Proof::Deferred)
        }
        match state.resource_owners.get(&resource_entity_id(&scope.key)) {
            Some(owner) if owner==&scope.owner=>Ok(Some(resource.clone())),
            None if !account_only_resource(resource)&&can_bootstrap=>Ok(None),
            _=>Err(Proof::Deferred),
        }
    }

    fn core_identity_present(&self,resource:&ResourceRecord)->bool{
        std::fs::metadata(self.resource_path(&resource.key).join("core/oplog")).is_ok_and(|m|m.is_file()&&m.len()>0)
    }
    async fn summary_clocks(&self,resource:&ResourceRecord)->Option<(u64,u64)>{
        let storage=storage_id(&resource.key);let state=self.state.lock().await;
        self.resource_inventory_durability.clocks(&state,&storage)
    }
    async fn read_kv_winners(&self,peer:[u8;32],generation:u64,resource:&ResourceRecord)->Result<Option<(Vec<KvWinner>,bool)>,ReplayError>{
        if !self.core_identity_present(resource){return Ok(None)}
        let mut latest=BTreeMap::<String,KvWinner>::new();let mut retained=0usize;let mut start=0u64;
        let mut previous:Option<String>=None;let mut strict=true;
        loop{
            if !self.inventory_route(peer,generation).await{return Err(ReplayError::Retired)}
            let blocks=self.backends.blocks(self.resource_path(&resource.key),start,LOCAL_SCAN_ROWS).await?;
            if blocks.is_empty(){break}
            for block in blocks{
                let (id,payload)=decode_core_entry_owned(&resource.key,start,block);
                start=start.checked_add(1).ok_or("core history index overflow")?;
                if strict{if previous.as_ref().is_some_and(|p|p>=&id){strict=false;previous=None}else{previous=Some(id.clone())}}
                let Ok(op)=kv_read_metadata::decode(&payload)else{return Ok(None)};
                if let Some((revision,_,prior))=latest.get(op.key.as_ref()){
                    if *revision==op.revision&&prior!=&payload{return Err(ReplayError::Conflict("equal KV revision has contradictory payload".into()))}
                    if *revision>=op.revision{continue}retained-=prior.len();
                }else if latest.len()==256{return Ok(None)}
                retained+=payload.len();if retained>8*1024*1024{return Ok(None)}
                latest.insert(op.key.into_owned(),(op.revision,id,payload));
            }
        }
        let mut winners=latest.into_values().collect::<Vec<_>>();
        winners.sort_unstable_by(|l,r|l.1.cmp(&r.1));
        Ok(Some((winners,strict)))
    }
    async fn winner_summary(&self,peer:[u8;32],generation:u64,resource:&ResourceRecord,scope:&Scope,
        winners:&[KvWinner],strict:bool)->Result<Option<Summary>,ReplayError>{
        let mut hasher=SummaryHash::new(scope,SummaryMode::KvWinners)?;
        let mut identities=BTreeMap::new();let mut revisions=BTreeMap::new();
        for (_,id,payload) in winners{
            if identities.insert(id.as_str(),digest(payload)).is_some(){return Err(ReplayError::Conflict("two KV winners share one immutable mutation ID".into()))}
            revisions.insert(KvIdentity::from_payload(payload)?,digest(payload));
            hasher.row(resource.kind,id,payload)?;
        }
        // Strict immutable ID order proved uniqueness in the first scan. For
        // mixed order, verify that no losing/history row contradicts a winner's
        // immutable ID. Exact duplicate body is benign, conflicting body is not.
        if !strict{
            let mut start=0u64;let mut found=BTreeSet::new();
            loop{
                if !self.inventory_route(peer,generation).await{return Err(ReplayError::Retired)}
                let blocks=self.backends.blocks(self.resource_path(&resource.key),start,LOCAL_SCAN_ROWS).await?;
                if blocks.is_empty(){break}
                for block in blocks{
                    let (id,payload)=decode_core_entry_ref(&resource.key,start,&block);
                    start=start.checked_add(1).ok_or("core summary index overflow")?;
                    if let Some(wanted)=identities.get(id.as_ref()){
                        if digest(payload)!=*wanted{return Err(ReplayError::Conflict("KV winning mutation ID has contradictory historical body".into()))}found.insert(id.into_owned());
                    }
                    let revision=KvIdentity::from_payload(payload)?;
                    if revisions.get(&revision).is_some_and(|hash|digest(payload)!=*hash){return Err(ReplayError::Conflict("KV winner revision has contradictory historical body".into()))}
                }
            }
            if found.len()!=identities.len(){return Ok(None)}
        }
        let Some((mutation,kv))=self.summary_clocks(resource).await else{return Ok(None)};
        Ok(hasher.finish(mutation,kv))
    }
    async fn strict_history_summary(&self,peer:[u8;32],generation:u64,resource:&ResourceRecord,scope:&Scope)->Result<Option<Summary>,ReplayError>{
        if !self.core_identity_present(resource){return Ok(None)}
        let mut hasher=SummaryHash::new(scope,SummaryMode::StrictHistory)?;
        let mut previous:Option<String>=None;let mut start=0u64;
        loop{
            if !self.inventory_route(peer,generation).await{return Err(ReplayError::Retired)}
            let blocks=self.backends.blocks(self.resource_path(&resource.key),start,LOCAL_SCAN_ROWS).await?;
            if blocks.is_empty(){break}
            for block in blocks{
                let (id,payload)=decode_core_entry_ref(&resource.key,start,&block);
                start=start.checked_add(1).ok_or("core summary index overflow")?;
                // Exact same order + strict monotonic IDs proves uniqueness
                // without inventing an order-independent hash or tombstone set.
                if previous.as_deref().is_some_and(|p|p>=id.as_ref()){return Ok(None)}
                if hasher.row(resource.kind,id.as_ref(),payload).is_err(){return Ok(None)}
                previous=Some(id.into_owned());
            }
        }
        let Some((mutation,kv))=self.summary_clocks(resource).await else{return Ok(None)};
        Ok(hasher.finish(mutation,kv))
    }
    pub(super) async fn prepare_kv_replay(&self,peer:[u8;32],resource:&ResourceRecord)->Result<Option<(Vec<KvWinner>,Option<(Scope,Summary)>)>,ReplayError>{
        let scope=self.query_scope(peer,"",resource).await?;
        let Some(target)=&self.peer_replay_target else{return Err(ReplayError::Retired)};
        let lifecycle=self.resource_lifecycle_lock(&storage_id(&resource.key)).lock_owned().await;
        let Some((winners,strict))=self.read_kv_winners(peer,target.generation,resource).await?else{return Ok(None)};
        // Same bounded winner projection shared by sender and receiver; no
        // duplicated revision/tombstone selection rules.
        let summary=self.winner_summary(peer,target.generation,resource,&scope,&winners,strict).await?;
        drop(lifecycle);
        self.scope_still_current(peer,"",resource,&scope).await?;
        Ok(Some((winners,summary.map(|s|(scope,s)))))
    }
    pub(super) async fn try_strict_history_summary(&self,peer:[u8;32],group_id:&str,resource:&ResourceRecord)->Result<bool,ReplayError>{
        if resource.kind!=ResourceKind::AppendOnlyLog{return Ok(false)}
        let scope=self.query_scope(peer,group_id,resource).await?;
        let Some(target)=&self.peer_replay_target else{return Err(ReplayError::Retired)};
        let lifecycle=self.resource_lifecycle_lock(&storage_id(&resource.key)).lock_owned().await;
        let summary=self.strict_history_summary(peer,target.generation,resource,&scope).await?;
        drop(lifecycle);
        self.scope_still_current(peer,group_id,resource,&scope).await?;
        match summary{Some(summary)=>self.try_resource_summary(peer,group_id,resource,&scope,summary).await,None=>Ok(false)}
    }
    pub(super) async fn receive_resource_inventory_summary(&self,peer:[u8;32],token:u64,group_id:String,scope:Scope,summary:Summary){
        let Some((event_peer,generation))=self.peer_event_generation else{return};
        if event_peer!=peer||!self.inventory_route(peer,generation).await||group_id.len()>1024||!scope.valid()||!summary.valid(scope.kind){return}
        let Ok(encoded)=serde_json::to_vec(&PeerFrame::ResourceInventorySummaryV1{token,group_id:group_id.clone(),scope:scope.clone(),summary:summary.clone()})else{return};
        if encoded.len()>MAX_QUERY_BYTES{return}let query_digest=digest(&encoded);drop(encoded);
        let sender=self.peer_account_id(peer);let storage=storage_id(&scope.key);
        let lifecycle=self.resource_lifecycle_lock(&storage).lock_owned().await;
        let eligible={let state=self.state.lock().await;Self::inventory_scope(&state,&sender,peer,&group_id,&scope)};
        let mut proof=match eligible{
            Ok(Some(resource)) if self.resource_inventory_durability.confirmed()&&(!account_only_resource(&resource)||self.scope_capable_incoming(peer))=>{
                let local=match summary.mode{
                    SummaryMode::StrictHistory=>self.strict_history_summary(peer,generation,&resource,&scope).await,
                    SummaryMode::LogicalHistory=>self.logical_history_summary(peer,generation,&group_id,&resource,&scope).await,
                    SummaryMode::KvWinners=>match self.read_kv_winners(peer,generation,&resource).await{
                        Ok(Some((winners,strict)))=>self.winner_summary(peer,generation,&resource,&scope,&winners,strict).await,
                        Ok(None)=>Ok(None),Err(error)=>Err(error),
                    },
                };
                match local{Ok(Some(local))if local==summary=>Proof::Have,Ok(_)=>Proof::Need,Err(ReplayError::Conflict(_))=>Proof::Conflict,Err(_)=>Proof::Deferred}
            }
            Ok(None)=>Proof::Need,_=>Proof::Deferred,
        };
        let current={let state=self.state.lock().await;Self::inventory_scope(&state,&sender,peer,&group_id,&scope)};
        drop(lifecycle);
        let still_current=matches!(current,Ok(Some(ref resource)) if self.resource_inventory_durability.confirmed()&&(!account_only_resource(resource)||self.scope_capable_incoming(peer)));
        if (!still_current||(summary.mode==SummaryMode::LogicalHistory&&!self.logical_history_capability.supports(&peer,generation)))&&proof==Proof::Have{proof=Proof::Deferred}
        if !self.inventory_route(peer,generation).await||self.peer_account_id(peer)!=sender{return}
        let _=self.send_transport_frame_to(&[peer],PeerFrame::ResourceInventoryReplyV1{token,query_digest,present:vec![proof]}).await;
    }

    async fn build_mixed_index(&self,peer:[u8;32],generation:u64,resource:&ResourceRecord,fresh:bool)->Result<Option<CachedMixed>,ReplayError>{
        use mixed_history_inventory::{Builder,BuildError,Identity};
        if resource.kind!=ResourceKind::AppendOnlyLog||!self.core_identity_present(resource){return Ok(None)}
        let path=self.resource_path(&resource.key);let storage=storage_id(&resource.key);
        // Existing backend identity open, not a create-on-absent proof. The
        // core's actual local key (not mirrored remote ResourceRecord key) binds
        // this incarnation under the lifecycle guard.
        let backend_key=self.backends.create(path.clone(),resource.kind).await?;
        let cached=self.resource_mixed_cache.take(&storage,&backend_key,&resource.public_key,fresh);
        if !fresh&&cached.is_none()&&self.resource_mixed_cache.overflowed(&storage,&backend_key,&resource.public_key){return Ok(None)}
        let (mut builder,budget,mut start,first)=if let Some(cached)=cached{
            let length=cached.index.physical_length();
            // Same local key and backend actor EOF/last actual row prove no
            // truncation. Accepted detached appends appear in tail probe.
            if length>0{
                let mut last=self.backends.blocks(path.clone(),length-1,1).await?;
                let Some(last)=last.pop()else{self.resource_mixed_cache.invalidate(&storage);return Err("mixed history storage truncated; repair required".into())};
                let (id,payload)=decode_core_entry_ref(&resource.key,length-1,&last);let body:[u8;32]=Sha256::digest(payload).into();
                if cached.index.prove(id.as_ref(),&body,Some(payload.len() as u64),u64::MAX,u64::MAX)!=mixed_history_inventory::Proof::Have{
                    self.resource_mixed_cache.invalidate(&storage);return Err(ReplayError::Conflict("mixed history cached tail boundary changed".into()))
                }
            }
            let tail=self.backends.blocks(path.clone(),length,LOCAL_SCAN_ROWS).await?;
            if tail.is_empty(){return Ok(Some(cached))}
            let minimum=length.checked_add(tail.len() as u64).ok_or("mixed history tail overflow")?;
            let CachedMixed{backend_key:_,resource_public_key:_,index,_budget,touch:_}=cached;
            let identity=index.identity().clone();
            let builder=index.begin_tail(&identity,minimum).map_err(|_|"mixed history local tail identity changed")?;
            (builder,_budget,length,Some(tail))
        }else{
            let Some((budget,epoch))=self.resource_mixed_cache.admit()else{return Ok(None)};
            let identity=Identity::new(&storage,&backend_key,epoch).ok_or("invalid local mixed-history incarnation")?;
            (Builder::new(identity,mixed_history_inventory::MAX_INDEX_BYTES),budget,0,None)
        };
        let mut first=first;
        loop{
            if !self.inventory_route(peer,generation).await{return Err(ReplayError::Retired)}
            let blocks=match first.take(){Some(blocks)=>blocks,None=>self.backends.blocks(path.clone(),start,LOCAL_SCAN_ROWS).await?};
            if blocks.is_empty(){break}
            for block in blocks{
                let (id,payload)=decode_core_entry_ref(&resource.key,start,&block);
                if !valid_resource_mutation_id(id.as_ref(),&storage){return Err("invalid mixed-history mutation identity".into())}
                match builder.push(start,id.as_ref(),payload,mutation_sequence(id.as_ref()).unwrap_or(0),0){
                    Ok(())=>{},Err(BuildError::Budget)=>{self.resource_mixed_cache.mark_overflow(&storage,&backend_key,&resource.public_key);return Ok(None)},
                    Err(BuildError::Conflict)=>return Err(ReplayError::Conflict("mixed history contains contradictory immutable body".into())),
                    Err(_)=>return Err("mixed history index incomplete".into()),
                }
                start=start.checked_add(1).ok_or("mixed history index overflow")?;
            }
        }
        let index=match builder.finish(start){Ok(index)=>index,Err(BuildError::Conflict)=>return Err(ReplayError::Conflict("mixed history contains contradictory immutable mutation ID".into())),
            Err(BuildError::Budget)=>{self.resource_mixed_cache.mark_overflow(&storage,&backend_key,&resource.public_key);return Ok(None)},Err(_)=>return Err("mixed history index EOF not proven".into())};
        Ok(Some(CachedMixed{backend_key,resource_public_key:resource.public_key.clone(),index,_budget:budget,touch:0}))
    }
    async fn logical_history_summary(&self,peer:[u8;32],generation:u64,group_id:&str,resource:&ResourceRecord,scope:&Scope)->Result<Option<Summary>,ReplayError>{
        if !self.logical_history_capability.supports(&peer,generation){return Ok(None)}
        // Summary is a fresh full authoritative scan, never cached receipt.
        let Some(cached)=self.build_mixed_index(peer,generation,resource,true).await?else{return Ok(None)};
        let canonical=serde_json::to_vec(&(group_id,scope)).map_err(|e|e.to_string())?;
        let summary=self.summary_clocks(resource).await.and_then(|(mutation,kv)|cached.index.summary(&canonical,mutation,kv))
            .map(|s|Summary{mode:SummaryMode::LogicalHistory,count:s.count,digest:hex::encode(s.digest)});
        self.resource_mixed_cache.put(&storage_id(&resource.key),cached);Ok(summary)
    }
    pub(super) async fn try_logical_history_summary(&self,peer:[u8;32],group_id:&str,resource:&ResourceRecord)->Result<bool,ReplayError>{
        if resource.kind!=ResourceKind::AppendOnlyLog{return Ok(false)}
        let Some(target)=&self.peer_replay_target else{return Err(ReplayError::Retired)};
        if !self.logical_history_capability.supports(&peer,target.generation){return Ok(false)}
        let scope=self.query_scope(peer,group_id,resource).await?;
        let lifecycle=self.resource_lifecycle_lock(&storage_id(&resource.key)).lock_owned().await;
        let summary=self.logical_history_summary(peer,target.generation,group_id,resource,&scope).await?;
        drop(lifecycle);self.scope_still_current(peer,group_id,resource,&scope).await?;
        match summary{Some(summary)=>self.try_resource_summary(peer,group_id,resource,&scope,summary).await,None=>Ok(false)}
    }
    async fn mixed_page_proof(&self,peer:[u8;32],generation:u64,storage:&str,resource:&ResourceRecord,entries:&[Entry])->Result<Option<Vec<Proof>>,ReplayError>{
        use mixed_history_inventory::Proof as LocalProof;
        if resource.kind!=ResourceKind::AppendOnlyLog||!self.logical_history_capability.supports(&peer,generation){return Ok(None)}
        let Some(cached)=self.build_mixed_index(peer,generation,resource,false).await?else{return Ok(None)};
        let Some((mutation,kv))=self.summary_clocks(resource).await else{return Ok(Some(vec![Proof::Deferred;entries.len()]))};
        let path=self.resource_path(&resource.key);let mut present=Vec::with_capacity(entries.len());
        for entry in entries{
            let Entry::Core{id,digest:wanted,..}=entry else{return Ok(Some(vec![Proof::Deferred;entries.len()]))};
            let mut expected=[0u8;32];if hex::decode_to_slice(wanted,&mut expected).is_err(){return Ok(Some(vec![Proof::Conflict;entries.len()]))}
            let proof=match cached.index.prove(id,&expected,None,mutation,kv){
                LocalProof::Need|LocalProof::MissingClock=>Proof::Need,LocalProof::Conflict=>Proof::Conflict,
                LocalProof::Have=>{
                    let Some(position)=cached.index.physical_position(id)else{return Ok(Some(vec![Proof::Deferred;entries.len()]))};
                    let Ok(mut blocks)=self.backends.blocks(path.clone(),position,1).await else{return Ok(Some(vec![Proof::Deferred;entries.len()]))};
                    let Some(block)=blocks.pop()else{return Ok(Some(vec![Proof::Deferred;entries.len()]))};
                    let (actual,payload)=decode_core_entry_ref(&resource.key,position,&block);
                    if actual.as_ref()!=id.as_str()||!cached.index.matches_observed(id,position,payload){return Ok(Some(vec![Proof::Conflict;entries.len()]))}
                    self.core_row_proof(storage,resource,entry,payload).await
                }
            };present.push(proof);
        }
        self.resource_mixed_cache.put(storage,cached);Ok(Some(present))
    }

    async fn core_row_proof(&self,storage:&str,resource:&ResourceRecord,entry:&Entry,payload:&[u8])->Proof{
        let Entry::Core{id,digest:wanted,kv:want_kv}=entry else{return Proof::Deferred};
        if digest(payload)!=*wanted{return Proof::Conflict}
        let kv=if resource.kind==ResourceKind::KeyValue{
            match KvIdentity::from_payload(payload){Ok(actual)if want_kv.as_ref()==Some(&actual)=>Some(actual.counter),_=>return Proof::Conflict}
        }else{None};
        let state=self.state.lock().await;
        if !self.resource_inventory_durability.confirmed(){Proof::Deferred}
        else if self.resource_inventory_durability.covers(&state,storage,mutation_sequence(id),kv){Proof::Have}else{Proof::Need}
    }
    async fn core_inventory(&self,peer:[u8;32],generation:u64,storage:&str,resource:&ResourceRecord,entries:&[Entry])->Vec<Proof>{
        let mut present=vec![Proof::Need;entries.len()];
        let path=self.resource_path(&resource.key);
        let core=path.join("core");
        if !std::fs::metadata(core.join("oplog")).is_ok_and(|m|m.is_file()&&m.len()>0){
            if !matches!(std::fs::symlink_metadata(&core),Err(e) if e.kind()==std::io::ErrorKind::NotFound){present.fill(Proof::Deferred)}
            return present
        }
        // A strict, complete physical ordering proves uniqueness. EOF probe
        // under the lifecycle lock also observes any accepted detached append.
        let order={self.resource_inventory_order.lock().await.get(storage).filter(|i|i.public_key==resource.public_key).cloned()};
        if resource.kind==ResourceKind::AppendOnlyLog&&let Some(order)=order{
            match self.backends.blocks(path.clone(),order.physical_length,1).await {
                Ok(tail) if tail.is_empty()=>{
                    for (i,entry) in entries.iter().enumerate(){
                        let mut low=0u64;let mut high=order.physical_length;
                        while low<high{
                            if !self.inventory_route(peer,generation).await{present.fill(Proof::Deferred);return present}
                            let mid=low+(high-low)/2;
                            let Ok(mut blocks)=self.backends.blocks(path.clone(),mid,1).await else{present[i]=Proof::Deferred;break};
                            let Some(block)=blocks.pop()else{present[i]=Proof::Deferred;break};
                            let (id,payload)=decode_core_entry_ref(&resource.key,mid,&block);
                            match id.as_ref().cmp(entry.id()){
                                std::cmp::Ordering::Less=>low=mid+1,std::cmp::Ordering::Greater=>high=mid,
                                std::cmp::Ordering::Equal=>{present[i]=self.core_row_proof(storage,resource,entry,payload).await;break}
                            }
                        }
                    }
                    return present
                }
                Ok(_)=>{},Err(_)=>{present.fill(Proof::Deferred);return present}
            }
        }
        if resource.kind==ResourceKind::AppendOnlyLog&&self.logical_history_capability.supports(&peer,generation){
            match self.mixed_page_proof(peer,generation,storage,resource,entries).await{
                Ok(Some(proofs))=>return proofs,Ok(None)=>{},
                Err(ReplayError::Conflict(_))=>{present.fill(Proof::Conflict);return present},
                Err(_)=>{present.fill(Proof::Deferred);return present},
            }
        }
        // Mixed/legacy writer order: one bounded memory scan per page, no
        // positional identity or max-clock inference. Remember only strict
        // sorted order, not individual content/peer coverage.
        let mut start=0u64;let mut previous:Option<String>=None;let mut sorted=true;
        loop{
            if !self.inventory_route(peer,generation).await{present.fill(Proof::Deferred);return present}
            let Ok(blocks)=self.backends.blocks(path.clone(),start,LOCAL_SCAN_ROWS).await else{present.fill(Proof::Deferred);return present};
            if blocks.is_empty(){break}
            let count=blocks.len() as u64;
            for (offset,block) in blocks.iter().enumerate(){
                let Some(index)=start.checked_add(offset as u64)else{present.fill(Proof::Deferred);return present};
                let (id,payload)=decode_core_entry_ref(&resource.key,index,block);
                if sorted{
                    if previous.as_deref().is_some_and(|p|p>=id.as_ref()){sorted=false;previous=None}else{previous=Some(id.to_string())}
                }
                let actual_kv=if resource.kind==ResourceKind::KeyValue{match KvIdentity::from_payload(payload){Ok(v)=>Some(v),Err(_)=>{present.fill(Proof::Conflict);return present}}}else{None};
                for (i,entry) in entries.iter().enumerate(){
                    if present[i]==Proof::Conflict{continue}
                    // Exact key digest + revision identifies logical conflict
                    // even when the conflicting row uses a different mutation ID.
                    if core_row_conflicts(entry,id.as_ref(),actual_kv.as_ref(),payload){present[i]=Proof::Conflict;continue}
                    if id.as_ref()==entry.id(){present[i]=self.core_row_proof(storage,resource,entry,payload).await;}
                }
            }
            let Some(next)=start.checked_add(count)else{present.fill(Proof::Deferred);return present}; start=next;
        }
        let mut orders=self.resource_inventory_order.lock().await;
        if sorted{if orders.len()>=128&&!orders.contains_key(storage){orders.clear()}orders.insert(storage.into(),OrderedCore{public_key:resource.public_key.clone(),physical_length:start});}
        else{orders.remove(storage);}
        present
    }

    // Physical delivery proof only for an exact live mutation, never a
    // whole KV logical winner proof. A recent strict commit records its actual
    // backend position; still reread exact bytes and durable registry clocks.
    // Missing/stale hint descends unchanged full inventory conflict proof.
    async fn recent_live_core_proof(&self,storage:&str,resource:&ResourceRecord,entry:&Entry)->Option<Proof>{
        let hint={self.live_core_receipts.lock().unwrap_or_else(|e|e.into_inner()).get(&(storage.to_owned(),entry.id().to_owned())).cloned()};
        let (key,position)=hint?;
        if key!=resource.public_key||!self.core_identity_present(resource){return None}
        let Ok(mut blocks)=self.backends.blocks(self.resource_path(&resource.key),position,1).await else{return Some(Proof::Deferred)};
        let Some(block)=blocks.pop()else{return None};
        let (id,payload)=decode_core_entry_ref(&resource.key,position,&block);
        if id.as_ref()!=entry.id(){return None}
        Some(self.core_row_proof(storage,resource,entry,payload).await)
    }
    pub(super) fn note_live_core_commit(&self,resource:&ResourceRecord,mutation_id:&str,physical_length:u64){
        let Some(position)=physical_length.checked_sub(1)else{return};
        let mut hints=self.live_core_receipts.lock().unwrap_or_else(|e|e.into_inner());
        if hints.len()>=1024{hints.clear()}
        hints.insert((storage_id(&resource.key),mutation_id.into()),(resource.public_key.clone(),position));
    }

    pub(super) async fn receive_resource_inventory_query(&self, peer:[u8;32], token:u64,
        group_id:String, scope:Scope, entries:Vec<Entry>,live_receipt:bool) {
        let Some((event_peer,generation))=self.peer_event_generation else{return};
        if event_peer!=peer||!self.inventory_route(peer,generation).await||group_id.len()>1024
            ||!scope.valid()||!valid_entries(&scope.key,scope.kind,&entries)
            ||(live_receipt&&(entries.len()!=1||!self.live_receipt_capability.supports(&peer,generation))) {return}
        let Ok(encoded)=serde_json::to_vec(&PeerFrame::ResourceInventoryQueryV1 {token,group_id:group_id.clone(),scope:scope.clone(),entries:entries.clone(),live_receipt})else{return};
        if encoded.len()>MAX_QUERY_BYTES{return}
        let query_digest=digest(&encoded); drop(encoded);
        let sender=self.peer_account_id(peer);
        let storage=storage_id(&scope.key);
        let lifecycle=self.resource_lifecycle_lock(&storage).lock_owned().await;
        let mut present=vec![Proof::Need;entries.len()];
        let eligible={let state=self.state.lock().await;Self::inventory_scope(&state,&sender,peer,&group_id,&scope)};
        if let Ok(Some(resource))=eligible.as_ref() {
            if !self.resource_inventory_durability.confirmed()||(account_only_resource(resource)&&!self.scope_capable_incoming(peer)){present.fill(Proof::Deferred)}
            else if matches!(resource.kind,ResourceKind::KeyValue|ResourceKind::AppendOnlyLog) {
                if live_receipt&&let Some(proof)=self.recent_live_core_proof(&storage,resource,&entries[0]).await{present[0]=proof;}
                else{present=self.core_inventory(peer,generation,&storage,resource,&entries).await;}
            } else {
                for (i,entry) in entries.iter().enumerate(){
                    let Entry::File{id,path,digest:wanted}=entry else{continue};
                    let _file=self.file_mutation_lock(&storage,path).lock_owned().await;
                    if self.file_path_requires_recovery(&storage,path){present[i]=Proof::Deferred;continue}
                    // A durable journal may still exist after failed registry fsync,
                    // despite converged in-memory metadata. No write during proof.
                    let _gate=self.file_mutation_intent_gate.lock().await;
                    if !matches!(load_file_mutation_intent_for_path(&self.base_path,self.state_key.as_ref(),&resource.key,path),Ok(None)){
                        present[i]=Proof::Deferred;continue
                    }
                    let (revision,tombstone,clock)={let state=self.state.lock().await;
                        (state.file_revisions.get(&storage).and_then(|r|r.get(path)).cloned(),
                         state.file_tombstones.get(&storage).is_some_and(|p|p.contains(path)),
                         self.resource_inventory_durability.clocks(&state,&storage).map(|(mutation,_)|mutation))};
                    let Some(revision)=revision else{continue};
                    let equal=revision==*id;
                    if !equal&&!mutation_is_newer(&revision,id){continue}
                    if mutation_sequence(&revision).is_some_and(|seq|clock.is_none_or(|v|v<seq)) {
                        if !equal{present[i]=Proof::Deferred;continue}
                        // Exact stale mutation path persists its incoming sequence marker.
                        continue
                    }
                    if mutation_sequence(id).is_some_and(|seq|clock.is_none_or(|v|v<seq)){continue}
                    let backend=self.resource_path(&resource.key);
                    if !existing_file_backend_identity(&backend){present[i]=Proof::Deferred;continue}
                    present[i]=match self.backends.file(backend,FileOperation::GetLocalForRecovery(path.clone())).await {
                        Ok(FileResult::Value(Some(bytes))) if !tombstone && (!equal||wanted.as_ref().is_some_and(|w|digest(&bytes)==*w))=>Proof::Have,
                        Ok(FileResult::Value(None)) if tombstone&&(!equal||wanted.is_none())=>Proof::Have,
                        Ok(FileResult::Value(_))=>Proof::Conflict,_=>Proof::Deferred,
                    };
                }
            }
        } else if let Err(reason)=eligible {present.fill(reason)}
        // Revalidate metadata, owner and ACL before emitting any positive proof.
        let current={let state=self.state.lock().await;Self::inventory_scope(&state,&sender,peer,&group_id,&scope)};
        drop(lifecycle);
        match current {
            Ok(Some(ref resource)) if self.resource_inventory_durability.confirmed()&&(!account_only_resource(resource)||self.scope_capable_incoming(peer))=>{},
            Ok(Some(_))=>present.fill(Proof::Deferred),Ok(None)=>present.fill(Proof::Need),Err(reason)=>present.fill(reason),
        }
        if !self.inventory_route(peer,generation).await||self.peer_account_id(peer)!=sender
            ||(live_receipt&&!self.live_receipt_capability.supports(&peer,generation)){return}
        let _=self.send_transport_frame_to(&[peer],PeerFrame::ResourceInventoryReplyV1 {token,query_digest,present}).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inventory_identity_is_body_and_mutation_not_clock_or_url(){
        let a=Entry::from_mutation(ResourceKind::AppendOnlyLog,"a",ResourceMutationRef::CoreBlock{block:b"first"}).unwrap();
        assert_eq!(a,Entry::from_mutation(ResourceKind::AppendOnlyLog,"a",ResourceMutationRef::CoreBlock{block:b"first"}).unwrap());
        assert_ne!(a,Entry::from_mutation(ResourceKind::AppendOnlyLog,"a",ResourceMutationRef::CoreBlock{block:b"changed"}).unwrap());
        assert_ne!(a,Entry::from_mutation(ResourceKind::AppendOnlyLog,"b",ResourceMutationRef::CoreBlock{block:b"first"}).unwrap());
        assert_ne!(Entry::from_mutation(ResourceKind::Hyperdrive,"a",ResourceMutationRef::FilePut{path:"/one",bytes:b""}).unwrap(),Entry::from_mutation(ResourceKind::Hyperdrive,"a",ResourceMutationRef::FileDelete{path:"/one"}).unwrap());
    }
    #[test]
    fn classified_debt_preserves_independent_semantic_failures_but_stops_transport_attempt(){
        let mut debt=None;
        retain_debt(&mut debt,ReplayError::Deferred("first".into())).unwrap();
        retain_debt(&mut debt,ReplayError::Deferred("second".into())).unwrap();
        assert!(matches!(&debt,Some(ReplayError::Deferred(v)) if v=="first"));
        assert!(matches!(retain_debt(&mut debt,ReplayError::Transient("timeout".into())),Err(ReplayError::Transient(_))));
        assert!(matches!(retain_debt(&mut debt,ReplayError::Retired),Err(ReplayError::Retired)));
    }
    #[test]
    fn wire_proof_does_not_conflate_need_conflict_and_deferred(){
        let p=[Proof::Have,Proof::Need,Proof::Conflict,Proof::Deferred];
        let encoded=serde_json::to_vec(&p).unwrap();
        assert_eq!(encoded.as_slice(),b"[\"have\",\"need\",\"conflict\",\"deferred\"]");
        assert_eq!(serde_json::from_slice::<Vec<Proof>>(&encoded).unwrap().as_slice(),p.as_slice());
    }

    fn fixture_scope()->Scope{
        Scope{key:ResourceKey{app_id:"synthetic".into(),resource_id:"history".into()},owner:"a".repeat(64),fingerprint:"b".repeat(64),kind:ResourceKind::AppendOnlyLog}
    }
    #[test]
    fn summary_domain_separates_order_identity_owner_and_mode(){
        let scope=fixture_scope();
        let make=|scope:&Scope,mode:SummaryMode,rows:&[(&str,&[u8])]|{
            let mut h=SummaryHash::new(scope,mode).unwrap();
            for (id,payload) in rows{h.row(ResourceKind::AppendOnlyLog,id,payload).unwrap()}
            h.finish(u64::MAX,u64::MAX).unwrap()
        };
        let rows=[("id1",b"payload-a".as_slice()),("id2",b"payload-b".as_slice())];
        let same=make(&scope,SummaryMode::StrictHistory,&rows);
        assert_eq!(same,make(&scope,SummaryMode::StrictHistory,&rows));
        assert_ne!(same,make(&scope,SummaryMode::StrictHistory,&[rows[1],rows[0]]));
        assert_ne!(same,make(&scope,SummaryMode::StrictHistory,&[("id1",b"changed"),rows[1]]));
        let mut other=scope.clone();other.owner="c".repeat(64);
        assert_ne!(same,make(&other,SummaryMode::StrictHistory,&rows));
        assert_ne!(same,make(&scope,SummaryMode::KvWinners,&rows));
    }
    #[test]
    fn summary_rejects_clock_debt_and_empty_coverage(){
        let scope=fixture_scope();
        let mut h=SummaryHash::new(&scope,SummaryMode::StrictHistory).unwrap();
        let id=format!("{:016x}{}",7,"a".repeat(144));
        h.row(ResourceKind::AppendOnlyLog,&id,b"payload").unwrap();
        assert!(h.finish(6,0).is_none());
        assert!(SummaryHash::new(&scope,SummaryMode::StrictHistory).unwrap().finish(0,0).is_none());
    }

    #[test]
    fn recovered_in_memory_clock_is_not_durable_until_registry_barrier(){
        let mut state=ServiceState::default();let storage="synthetic-storage";
        state.resource_mutation_sequences.insert(storage.into(),4);
        state.kv_revision_sequences.insert(storage.into(),3);
        let durable=Durability::new(true);
        assert!(durable.covers(&state,storage,Some(4),Some(3)));
        durable.recover_clock(storage,Some(4));state.resource_mutation_sequences.insert(storage.into(),9);
        durable.recover_clock(storage,Some(9));state.resource_mutation_sequences.insert(storage.into(),12);
        assert!(durable.covers(&state,storage,Some(4),Some(3)));
        assert!(!durable.covers(&state,storage,Some(9),None));
        durable.registry_commit(false);assert!(!durable.covers(&state,storage,Some(4),None));
        durable.directory_only();assert!(!durable.covers(&state,storage,Some(9),None));
        durable.registry_commit(true);assert!(durable.covers(&state,storage,Some(12),Some(3)));
    }
    #[test]
    fn different_mutation_id_cannot_hide_conflicting_same_kv_revision(){
        let revision=centeral_core::kv::Revision{counter:7,writer:[5;32]};
        let a=centeral_core::kv::KvOp::put("synthetic-key",b"a".to_vec(),revision).unwrap().encode().unwrap();
        let b=centeral_core::kv::KvOp::put("synthetic-key",b"b".to_vec(),revision).unwrap().encode().unwrap();
        let later=centeral_core::kv::KvOp::put("synthetic-key",b"b".to_vec(),centeral_core::kv::Revision{counter:8,writer:[5;32]}).unwrap().encode().unwrap();
        let expected=Entry::from_mutation(ResourceKind::KeyValue,"first",ResourceMutationRef::CoreBlock{block:&a}).unwrap();
        assert!(core_row_conflicts(&expected,"different",Some(&KvIdentity::from_payload(&b).unwrap()),&b));
        assert!(!core_row_conflicts(&expected,"different",Some(&KvIdentity::from_payload(&a).unwrap()),&a));
        assert!(!core_row_conflicts(&expected,"different",Some(&KvIdentity::from_payload(&later).unwrap()),&later));
    }

}
