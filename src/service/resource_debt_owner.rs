//! Exact-scope local recovery ownership. Durable obligations are not network
//! authority and transport send success is never a durable receipt.
use super::*;
use resource_recovery_debt::{Direction,Peer,Reason,Scope,Ticket,Trigger};
use resource_inventory::{ReplayError,Scope as InventoryScope};

#[derive(Clone)]
pub(super) struct Context {
    peer:Peer,scope:Scope,ticket:Option<Ticket>,
    local:String,target:PeerReplayRequest,
    mutation_clock:Option<u64>,kv_clock:Option<u64>,account_revision:String,group_revision:Option<String>,
}
impl Context {pub(super) fn target(&self)->&PeerReplayRequest{&self.target}}
#[derive(Clone)]
pub(super) struct PeerContext {peer:Peer,ticket:Option<Ticket>,local:String,target:PeerReplayRequest,inventory_identity:Option<String>}
#[derive(Debug, Clone,Copy,PartialEq,Eq)]
pub(super) enum Coverage { Complete, Empty, Retired }

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum DebtRecording { Durable, Dirty, Unavailable }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum ReopenCadence { Immediate, Folded }
impl ReopenCadence {
    fn accepted_replica(already_applied: bool) -> Self {
        // A previously appended body with missing registry proof is an
        // actual recovered journal, not a successful new delivery burst.
        if already_applied { Self::Immediate } else { Self::Folded }
    }
}
pub(super) struct PassError {pub(super) kind:ReplayError,context:Option<Context>,recorded:Option<DebtRecording>}
impl From<ReplayError> for PassError {fn from(kind:ReplayError)->Self{Self{kind,context:None,recorded:None}}}
impl From<String> for PassError {fn from(value:String)->Self{ReplayError::from(value).into()}}
impl From<&str> for PassError {fn from(value:&str)->Self{ReplayError::from(value).into()}}
impl std::fmt::Display for PassError {fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{write!(f,"{}",self.kind)}}
impl PassError {
    pub(super) fn scoped(kind:ReplayError,context:Option<Context>,recorded:Option<DebtRecording>)->Self{Self{kind,context,recorded}}
}
pub(super) fn reason(kind:&ReplayError)->Reason{match kind{
    ReplayError::Retired=>Reason::CommitUncertain,ReplayError::Transient(_)=>Reason::TransportExhausted,
    ReplayError::Conflict(_)=>Reason::Conflict,ReplayError::Deferred(_)=>Reason::SemanticDeferred,
    ReplayError::Incompatible=>Reason::Incompatible,
}}
// Existing shared resource model: an explicitly local owner may write
// unshared data, but a shared resource requires a unique current write role.
// For a particular outbound group, the receiver admits the sender only as a
// writer in that same group; a writable *different* group is not authority.
pub(super) fn local_group_writer(group:&GroupRecord,local:&str)->bool{
    unique_group_member_index(group,local).ok().flatten().is_some_and(|i|group.members[i].role.can_write())
}
pub(super) fn outbound_group(group:&GroupRecord,local:&str,remote:&str,key:&ResourceKey)->bool{
    group.resources.contains(key)&&local_group_writer(group,local)
        &&unique_group_member_index(group,remote).ok().flatten().is_some()
}
fn peer_for(state:&ServiceState,target:&PeerReplayRequest)->Option<Peer>{
    Peer::new(&state.local_public_key,&target.account,target.peer,Direction::Outbound)
}
fn scope_for(state:&ServiceState,group_id:&str,resource:&ResourceRecord)->Option<Scope>{
    if resource.kind==ResourceKind::OwnedOperationFeed{return None}
    if !state.resources.iter().any(|r|r==resource)||state.pending_resource_deletions.contains(&resource.key){return None}
    let owner=state.resource_owners.get(&resource_entity_id(&resource.key))?;
    Scope::new(&storage_id(&resource.key),owner,&InventoryScope::fingerprint(resource).ok()?,group_id)
}
// This is a local authority/change observation only, not remote coverage.
// Broad clear requires all resources actually attested, current full own-device
// scope unchanged, and the exact durable debt ticket unchanged.
fn own_inventory_identity(state:&ServiceState,target:&PeerReplayRequest)->Option<String>{
    if !linked_device_for_account(state,target.peer,&target.account){return None}
    let mut hash=Sha256::new();hash.update(b"mysync-debt-own-enumeration-v1\0");
    hash.update((state.account_state_revision.len() as u64).to_be_bytes());hash.update(state.account_state_revision.as_bytes());
    for resource in &state.resources{
        let scope=scope_for(state,"",resource)?;
        let encoded=serde_json::to_vec(&scope).ok()?;
        hash.update((encoded.len() as u64).to_be_bytes());hash.update(encoded);
        let storage=storage_id(&resource.key);
        for clock in [state.resource_mutation_sequences.get(&storage),state.kv_revision_sequences.get(&storage)]{
            hash.update([u8::from(clock.is_some())]);hash.update(clock.copied().unwrap_or(0).to_be_bytes());
        }
    }
    hash.update((state.resources.len() as u64).to_be_bytes());Some(hex::encode(hash.finalize()))
}

impl CenteralService {
    fn debt_registry_available(&self)->bool{self.state_key.is_some()||cfg!(test)}
    pub(super) async fn begin_peer_debt(&self,target:&PeerReplayRequest)->Option<PeerContext>{
        let state=self.state.lock().await;let peer=peer_for(&state,target)?;
        let ticket=state.resource_recovery_debt.peer_ticket(&peer);
        let identity=ticket.as_ref().and_then(|_|own_inventory_identity(&state,target));
        Some(PeerContext{peer,ticket,local:state.local_public_key.clone(),target:target.clone(),inventory_identity:identity})
    }
    pub(super) async fn begin_resource_debt(&self,group_id:&str,resource:&ResourceRecord)->Option<Context>{
        let target=self.peer_replay_target.as_ref()?;
        let state=self.state.lock().await;self.debt_context(&state,target,group_id,resource)
    }
    fn debt_context(&self,state:&ServiceState,target:&PeerReplayRequest,group_id:&str,resource:&ResourceRecord)->Option<Context>{
        let peer=peer_for(state,target)?;let scope=scope_for(state,group_id,resource)?;
        let ticket=state.resource_recovery_debt.ticket(&peer,&scope);let storage=storage_id(&resource.key);
        Some(Context{peer,scope,ticket,local:state.local_public_key.clone(),target:target.clone(),
            mutation_clock:state.resource_mutation_sequences.get(&storage).copied(),kv_clock:state.kv_revision_sequences.get(&storage).copied(),
            account_revision:state.account_state_revision.clone(),group_revision:state.group_revisions.get(group_id).cloned()})
    }
    fn persist_debt_change(&self,state:&mut ServiceState,previous:Option<resource_recovery_debt::Ledger>,clearing:bool)->bool{
        if previous.is_none()&&!self.resource_debt_dirty.load(std::sync::atomic::Ordering::Acquire){return true}
        if !self.debt_registry_available(){return false}
        let commit=self.persist_resource_registry(state);
        let ok=matches!(commit,Ok(ResourceRegistryCommit::Durable));
        // Before rename, restore prior debt. After visible-but-uncertain rename,
        // keep the authoritative in-memory ledger and dirty status rather than
        // overwrite the visible new registry with an older state image.
        if matches!(commit,Err(_))&&clearing&&let Some(previous)=previous{state.resource_recovery_debt=previous;}
        // Preserve failed recorded debt in memory and retry only on an actual
        // subsequent recovery/resource event. Failed clear restores prior debt.
        self.resource_debt_dirty.store(!ok,std::sync::atomic::Ordering::Release);
        ok
    }
    pub(super) async fn record_resource_failure(&self,context:&Context,reason:Reason)->DebtRecording{
        if !self.debt_registry_available(){return DebtRecording::Unavailable}
        let ok={let mut state=self.state.lock().await;if state.local_public_key!=context.local{return DebtRecording::Unavailable}
            let old=state.resource_recovery_debt.clone();
            let changed=match state.resource_recovery_debt.record(&context.peer,&context.scope,reason){Ok(v)=>v,Err(_)=>return DebtRecording::Unavailable};
            self.persist_debt_change(&mut state,changed.then_some(old),false)};
        self.set_inventory_health(context.target.peer,context.target.generation,&context.target.account,Some(centeral_sdk::protocol::ResourceInventoryStatus::Deferred)).await;
        if ok{DebtRecording::Durable}else{DebtRecording::Dirty}
    }
    pub(super) async fn record_pass_failure(&self,peer:&PeerContext,error:&PassError){
        if let Some(recorded)=error.recorded{
            if recorded!=DebtRecording::Durable{tracing::warn!(?recorded,"resource recovery debt not yet confirmed durable; retain deferred state")}
            return // next actual event retries dirty state, not immediate duplicate persistence
        }
        if let Some(context)=&error.context{
            let recorded=self.record_resource_failure(context,reason(&error.kind)).await;
            if recorded!=DebtRecording::Durable{tracing::warn!(?recorded,"resource recovery debt not yet confirmed durable; retain deferred state")}
            return
        }
        if matches!(&error.kind,ReplayError::Retired)||!self.debt_registry_available(){return}
        let mut state=self.state.lock().await;if state.local_public_key!=peer.local{return}
        let old=state.resource_recovery_debt.clone();
        if let Ok(changed)=state.resource_recovery_debt.record_peer_inventory(&peer.peer,reason(&error.kind)){
            let _=self.persist_debt_change(&mut state,changed.then_some(old),false);
        }
    }
    pub(super) async fn clear_verified_resource(&self,context:&Context,group_id:&str,resource:&ResourceRecord)->bool{
        self.clear_verified_scope(context,group_id,resource,None).await
    }
    pub(super) async fn clear_verified_live(&self,context:&Context,group_id:&str,resource:&ResourceRecord,mutation_id:&str)->bool{
        self.clear_verified_scope(context,group_id,resource,Some(mutation_id)).await
    }
    async fn clear_verified_scope(&self,context:&Context,group_id:&str,resource:&ResourceRecord,live_id:Option<&str>)->bool{
        let Some(ticket)=context.ticket.as_ref()else{return live_id.is_none()};
        if self.resource_debt_revision_exhausted.load(std::sync::atomic::Ordering::Acquire){return false}
        if self.check_replay_resource(group_id,resource).await.is_err(){return false}
        let storage=storage_id(&resource.key);let _lifecycle=self.resource_lifecycle_lock(&storage).lock_owned().await;
        let mut state=self.state.lock().await;
        let own=linked_device_for_account(&state,context.target.peer,&context.target.account)&&(!account_only_resource(resource)||self.scope_capable_target(&context.target));
        let shared=!account_only_resource(resource)&&state.groups.iter().any(|g|g.id==group_id&&outbound_group(g,&state.local_public_key,&context.target.account,&resource.key));
        if !(own||shared)||self.peer_account_id(context.target.peer)!=context.target.account||state.local_public_key!=context.local||scope_for(&state,group_id,resource).as_ref()!=Some(&context.scope)
            ||state.account_state_revision!=context.account_revision||state.group_revisions.get(group_id)!=context.group_revision.as_ref()
            ||state.resource_mutation_sequences.get(&storage).copied()!=context.mutation_clock
            ||state.kv_revision_sequences.get(&storage).copied()!=context.kv_clock
            ||!self.network.as_ref().is_some_and(|n|n.is_current_generation(&context.target.peer,context.target.generation))
            ||!self.resource_inventory_capability.supports(&context.target.peer,context.target.generation)
            ||(live_id.is_some()&&!self.live_receipt_capability.supports(&context.target.peer,context.target.generation)){return false}
        let old=state.resource_recovery_debt.clone();
        let cleared=if let Some(id)=live_id{state.resource_recovery_debt.clear_verified_live(ticket,id)}else{state.resource_recovery_debt.clear_resource(ticket)};
        if !cleared{return false}
        self.persist_debt_change(&mut state,Some(old),true)
    }
    pub(super) async fn exclusive_live_current(&self,context:&Context,group_id:&str,resource:&ResourceRecord,mutation_id:&str)->bool{
        let state=self.state.lock().await;let storage=storage_id(&resource.key);
        let target=&context.target;
        let allowed=linked_device_for_account(&state,target.peer,&target.account)&&(!account_only_resource(resource)||self.scope_capable_target(target))
            ||!account_only_resource(resource)&&state.groups.iter().any(|g|g.id==group_id&&outbound_group(g,&state.local_public_key,&target.account,&resource.key));
        context.ticket.is_some()&&allowed&&self.peer_account_id(target.peer)==target.account&&state.local_public_key==context.local
            &&scope_for(&state,group_id,resource).as_ref()==Some(&context.scope)
            &&state.resource_mutation_sequences.get(&storage).copied()==context.mutation_clock
            &&state.kv_revision_sequences.get(&storage).copied()==context.kv_clock
            &&state.account_state_revision==context.account_revision&&state.group_revisions.get(group_id)==context.group_revision.as_ref()
            &&self.network.as_ref().is_some_and(|n|n.is_current_generation(&target.peer,target.generation))
            &&self.live_receipt_capability.supports(&target.peer,target.generation)
            &&state.resource_recovery_debt.exclusive_live_ticket(&context.peer,&context.scope,mutation_id)==context.ticket
    }
    pub(super) async fn reopen_live_debt_context(&self,context:&Context,group_id:&str,resource:&ResourceRecord,folded:bool){
        let target=&context.target;let storage=storage_id(&resource.key);
        let needed={let state=self.state.lock().await;
            state.local_public_key==context.local&&scope_for(&state,group_id,resource).as_ref()==Some(&context.scope)
            &&(linked_device_for_account(&state,target.peer,&target.account)&&(!account_only_resource(resource)||self.scope_capable_target(target))
                ||!account_only_resource(resource)&&state.groups.iter().any(|g|g.id==group_id&&outbound_group(g,&state.local_public_key,&target.account,&resource.key)))
            &&state.resource_recovery_debt.should_reopen(&context.peer,Trigger::RelevantResource(&storage))};
        if needed{
            let mut target=target.clone();target.sessions=false;
            if folded{self.schedule_folded_live_debt(target,&context.local).await;}
            else{self.reopen_exact_replay(target).await;}
        }
    }
    // Successful current live body + prior/folded debt is one useful event,
    // not an immediate full scan per write. Existing known-failure retry stays
    // immediate; only successful/folded work follows the quiet/max deadline.
    async fn schedule_folded_live_debt(&self,target:PeerReplayRequest,local:&str){
        match self.live_receipt_tracker.fold(target.clone(),local.to_owned()){
            Ok(false)=>{},
            Ok(true)=>if !self.spawn_live_receipt_worker(){
                self.live_receipt_tracker.worker_unavailable();
                self.reopen_folded_live_target(target,local).await;
            },
            Err(())=>self.reopen_folded_live_target(target,local).await,
        }
    }
    pub(super) async fn reopen_folded_live_target(&self,target:PeerReplayRequest,local:&str){
        let needed={let state=self.state.lock().await;state.local_public_key==local
            &&peer_for(&state,&target).is_some_and(|peer|state.resource_recovery_debt.has_peer_debt(&peer))};
        if needed{self.reopen_exact_replay(target).await;}
    }
    pub(super) async fn clear_verified_peer(&self,context:&PeerContext,all_attested:bool)->bool{
        let Some(ticket)=context.ticket.as_ref()else{return true};
        if self.resource_debt_revision_exhausted.load(std::sync::atomic::Ordering::Acquire){return false}
        if !all_attested||context.inventory_identity.is_none()||self.check_peer_replay().await.is_err(){return false}
        let mut state=self.state.lock().await;
        if self.peer_account_id(context.target.peer)!=context.target.account||state.local_public_key!=context.local||own_inventory_identity(&state,&context.target)!=context.inventory_identity
            ||!self.network.as_ref().is_some_and(|n|n.is_current_generation(&context.target.peer,context.target.generation))
            ||!self.resource_inventory_capability.supports(&context.target.peer,context.target.generation){return false}
        let old=state.resource_recovery_debt.clone();
        if !state.resource_recovery_debt.clear_peer_inventory(ticket){return false}
        self.persist_debt_change(&mut state,Some(old),true)
    }
    pub(super) async fn has_resource_debt(&self,peer:&PeerContext)->bool{
        let state=self.state.lock().await;state.local_public_key==peer.local&&(state.resource_recovery_debt.has_peer_debt(&peer.peer)||self.resource_debt_dirty.load(std::sync::atomic::Ordering::Acquire))
    }
    // Exact existing authenticated routes only. No polling. Explicit
    // backend recovery is immediately eligible as before.
    pub(super) async fn reopen_resource_debt(&self,resource:&ResourceRecord,backend_ready:bool){
        self.reopen_resource_debt_with_cadence(resource,backend_ready,ReopenCadence::Immediate).await;
    }
    // Newly accepted replicated content has already reached its real
    // destination. Only the *additional* recovery inventory pass is folded
    // using the existing peer owner (2s quiet, 15s hard maximum).
    pub(super) async fn reopen_replica_resource_debt(&self,resource:&ResourceRecord,backend_ready:bool,already_applied:bool){
        self.reopen_resource_debt_with_cadence(resource,backend_ready,ReopenCadence::accepted_replica(already_applied)).await;
    }
    async fn reopen_resource_debt_with_cadence(&self,resource:&ResourceRecord,backend_ready:bool,cadence:ReopenCadence){
        if resource.kind==ResourceKind::OwnedOperationFeed{return}
        let storage=storage_id(&resource.key);
        let (local,targets)={let state=self.state.lock().await;if state.resource_recovery_debt.is_empty()||!state.resources.iter().any(|r|r==resource){return}
            let trigger=if backend_ready{Trigger::BackendReady(&storage)}else{Trigger::RelevantResource(&storage)};
            let mut candidates=self.linked_device_peers(&state);
            if !account_only_resource(resource){
                let accounts=state.groups.iter().filter(|g|g.resources.contains(&resource.key)&&local_group_writer(g,&state.local_public_key)).flat_map(|g|g.members.iter())
                    .filter(|m|m.public_key!=state.local_public_key).filter_map(|m|decode_public_key(&m.public_key).ok()).collect::<BTreeSet<_>>();
                for peer in self.resolve_account_transports(accounts){
                    if candidates.iter().any(|t|t.peer==peer){continue}
                    if let Some(generation)=self.network.as_ref().and_then(|n|n.connection_generation(&peer)){
                        candidates.push(PeerReplayRequest{peer,generation,account:self.peer_account_id(peer),sessions:false});
                    }
                }
            }
            let targets=candidates.into_iter().filter(|target|self.resource_inventory_capability.supports(&target.peer,target.generation)
                &&(!account_only_resource(resource)||self.scope_capable_target(target))
                &&peer_for(&state,target).is_some_and(|peer|state.resource_recovery_debt.should_reopen(&peer,trigger))).collect::<Vec<_>>();
            (state.local_public_key.clone(),targets)};
        for target in targets{
            match cadence {
                ReopenCadence::Immediate=>self.reopen_exact_replay(target).await,
                ReopenCadence::Folded=>self.schedule_folded_live_debt(target,&local).await,
            }
        }
    }
}

#[derive(Clone)]
enum LiveRoute { Own(PeerReplayRequest), External{peer:[u8;32],account:String,generation:Option<u64>} }
impl LiveRoute {
    fn peer(&self)->[u8;32]{match self{Self::Own(t)=>t.peer,Self::External{peer,..}=>*peer}}
    fn account(&self)->&str{match self{Self::Own(t)=>&t.account,Self::External{account,..}=>account}}
    fn generation(&self)->Option<u64>{match self{Self::Own(t)=>Some(t.generation),Self::External{generation,..}=>*generation}}
}
struct LiveRecipient {route:LiveRoute,peer:Option<Peer>,failed:bool,had_debt:bool,exclusive:Option<Context>,job:Option<resource_live_receipt::JobKey>,compact:bool}
pub(super) struct LiveReport {local:String,owner:Option<String>,recipients:Vec<LiveRecipient>,attempted:bool}
impl LiveReport {
    pub(super) fn wire_needs(&self)->(bool,bool){
        // Empty report retained legacy encoding semantics. Once initial
        // recipient representation is selected it never changes per chunk.
        if self.recipients.is_empty(){return (true,false)}
        (self.recipients.iter().any(|r|!r.failed&&!r.compact),self.recipients.iter().any(|r|!r.failed&&r.compact))
    }
}

impl CenteralService {
    /// Before the existing local mutation registry commit, reserve coalesced
    /// pending delivery for exact eligible recipients. No per-chunk writes.
    /// Selected typed owner routes are retained exactly, never expanded.
    pub(super) fn prepare_local_pending_debt_locked(&self,state:&mut ServiceState,resource:&ResourceRecord,mutation_id:&str,selected:Option<&[PeerReplayRequest]>)->Option<resource_recovery_debt::Ledger>{
        if !self.debt_registry_available(){return None}
        let storage=storage_id(&resource.key);let previous=state.resource_recovery_debt.clone();let local=state.local_public_key.clone();
        if decode_public_key(&local).is_err(){return None}
        let mut changed=match state.resource_recovery_debt.invalidate_resource(&local,&storage){Ok(v)=>v,Err(_)=>{self.resource_debt_revision_exhausted.store(true,std::sync::atomic::Ordering::Release);false}};
        let mut recipients=Vec::<(Peer,Scope)>::new();
        if let Some(scope)=scope_for(state,"",resource){
            if let Some(selected)=selected{
                for target in selected.iter().filter(|t|linked_device_for_account(state,t.peer,&t.account)&&(!account_only_resource(resource)||self.scope_capable_target(t))){
                    if let Some(peer)=peer_for(state,target){recipients.push((peer,scope.clone()));}
                }
            }else{
                // Durable own-account audience includes offline linked devices;
                // this is a local obligation, not authorization to send to an old route.
                for peer in Self::linked_device_ids(state){if let Some(peer)=Peer::new(&local,&local,peer,Direction::Outbound){recipients.push((peer,scope.clone()));}}
            }
        }
        if selected.is_none()&&!account_only_resource(resource){
            for group in state.groups.iter().filter(|g|g.resources.contains(&resource.key)&&local_group_writer(g,&local)){
                let Some(scope)=scope_for(state,&group.id,resource)else{continue};
                let accounts=group.members.iter().filter(|m|m.public_key!=local).filter_map(|m|decode_public_key(&m.public_key).ok()).collect::<BTreeSet<_>>();
                for device in self.resolve_account_transports(accounts){let account=self.peer_account_id(device);
                    if outbound_group(group,&local,&account,&resource.key)&&trusted_peer_in_state(state,device,&account){
                        if let Some(peer)=Peer::new(&local,&account,device,Direction::Outbound){recipients.push((peer,scope.clone()));}
                    }
                }
            }
        }
        for (peer,scope) in recipients{match state.resource_recovery_debt.record_live_pending(&peer,&scope,mutation_id){
            Ok(v)=>changed|=v,Err(_)=>self.resource_debt_revision_exhausted.store(true,std::sync::atomic::Ordering::Release),
        }}
        changed.then_some(previous)
    }

    pub(super) fn invalidate_resource_debt_locked(&self,state:&mut ServiceState,storage:&str)->Option<resource_recovery_debt::Ledger>{
        if state.resource_recovery_debt.is_empty(){return None}
        let old=state.resource_recovery_debt.clone();let account=state.local_public_key.clone();
        match state.resource_recovery_debt.invalidate_resource(&account,storage){
            Ok(true)=>Some(old),Ok(false)=>None,Err(_)=>{self.resource_debt_revision_exhausted.store(true,std::sync::atomic::Ordering::Release);None}
        }
    }
    pub(super) async fn begin_live_report(&self,external:&[[u8;32]],own:&[PeerReplayRequest],group_id:&str,resource:&ResourceRecord,mutation_id:&str)->LiveReport{
        let state=self.state.lock().await;let local=state.local_public_key.clone();
        let owner=state.resource_owners.get(&resource_entity_id(&resource.key)).cloned();
        let mut recipients=Vec::with_capacity(external.len()+own.len());let storage=storage_id(&resource.key);
        for route in own.iter().cloned().map(LiveRoute::Own).chain(external.iter().copied().map(|peer|LiveRoute::External{
            peer,account:self.peer_account_id(peer),generation:self.network.as_ref().and_then(|n|n.connection_generation(&peer)),
        })){
            let identity=Peer::new(&local,route.account(),route.peer(),Direction::Outbound);
            let exclusive=route.generation().filter(|g|self.live_receipt_capability.supports(&route.peer(),*g)).and_then(|generation|{
                let target=PeerReplayRequest{peer:route.peer(),generation,account:route.account().into(),sessions:false};
                let mut context=self.debt_context(&state,&target,group_id,resource)?;
                context.ticket=Some(state.resource_recovery_debt.exclusive_live_ticket(&context.peer,&context.scope,mutation_id)?);
                Some(context)
            });
            let had_debt=exclusive.is_none()&&identity.as_ref().is_some_and(|p|state.resource_recovery_debt.should_reopen(p,Trigger::RelevantResource(&storage)));
            let compact=group_id.is_empty()&&matches!(&route,LiveRoute::Own(target)
                if self.resource_compact_negotiated(&target.peer,target.generation));
            recipients.push(LiveRecipient{route,peer:identity,failed:false,had_debt,exclusive,job:None,compact});
        }
        LiveReport{local,owner,recipients,attempted:false}
    }
    pub(super) fn arm_live_receipt_jobs(&self,report:&mut LiveReport,group_id:&str,resource:&ResourceRecord,mutation_id:&str,mutation:ResourceMutationRef<'_>){
        if !report.recipients.iter().any(|r|r.exclusive.is_some()){return}
        let Ok(entry)=resource_inventory::Entry::from_mutation(resource.kind,mutation_id,mutation)else{
            for r in &mut report.recipients{if r.exclusive.take().is_some(){r.had_debt=true}}
            return
        };
        let resource=Arc::new(resource.clone());let mut start=false;
        for r in &mut report.recipients{
            let Some(context)=r.exclusive.take()else{continue};
            let Some(job)=resource_live_receipt::Job::new(context,group_id,resource.clone(),mutation_id,entry.clone())else{r.had_debt=true;continue};
            let key=job.key.clone();match self.live_receipt_tracker.insert(job){Ok(spawn)=>{start|=spawn;r.job=Some(key)},Err(())=>r.had_debt=true}
        }
        if start&&!self.spawn_live_receipt_worker(){
            self.live_receipt_tracker.worker_unavailable();
            for r in &mut report.recipients{if r.job.take().is_some(){r.had_debt=true}}
        }
    }
    async fn live_send_one(&self,route:&LiveRoute,local:&str,owner:Option<&str>,group_id:&str,resource:&ResourceRecord,bytes:Arc<[u8]>,requires_scope:bool,compact:bool)->bool{
        let peer=route.peer();let account=route.account();
        if self.pairing_seed.is_some()&&!self.peer_has_account_proof(peer){return false}
        // One exact authority snapshot: original local account, current resource
        // owner/identity, current peer/account binding, trust and group membership.
        // No old body may cross a replacement account between separate reads.
        let allowed={let state=self.state.lock().await;
            state.local_public_key==local&&self.peer_account_id(peer)==account
            &&trusted_peer_in_state(&state,peer,account)
            &&state.resources.iter().any(|r|r==resource)&&!state.pending_resource_deletions.contains(&resource.key)
            &&state.resource_owners.get(&resource_entity_id(&resource.key)).map(String::as_str)==owner
            &&match route{
                LiveRoute::Own(target)=>linked_device_for_account(&state,target.peer,&target.account)&&(!requires_scope||self.scope_capable_target(target)),
                LiveRoute::External{generation:Some(_),..}=>!requires_scope&&state.groups.iter().any(|g|g.id==group_id&&outbound_group(g,local,account,&resource.key)),
                LiveRoute::External{generation:None,..}=>false,
            }
        };
        if !allowed{return false}
        match route{
            LiveRoute::Own(target) if compact=>self.send_compact_resource_bytes(target,resource,owner,bytes,requires_scope).await.is_ok(),
            LiveRoute::Own(target)=>self.send_own_device_bytes(target,bytes,requires_scope).await.is_ok(),
            LiveRoute::External{peer,generation:Some(generation),..}=>{
                if let Some(network)=self.network.as_ref(){network.send_shared_on_generation(*peer,*generation,bytes).await.is_ok()}else{false}
            }
            LiveRoute::External{generation:None,..}=>false,
        }
    }
    pub(super) async fn send_live_resource_chunk(&self,report:&mut LiveReport,group_id:&str,resource:&ResourceRecord,json:Option<Arc<[u8]>>,compact_bytes:Option<Arc<[u8]>>,compact_kind:bool,requires_scope:bool)->Result<(),String>{
        if report.recipients.is_empty(){return Ok(())}
        report.attempted=true;let mut sent=false;
        let indices=report.recipients.iter().enumerate().filter_map(|(i,r)|(!r.failed).then_some(i)).collect::<Vec<_>>();
        for batch in indices.chunks(MAX_CONCURRENT_PEER_SENDS){
            let mut pending=batch.iter().copied().collect::<BTreeSet<_>>();let mut sends=tokio::task::JoinSet::new();
            let resource=Arc::new((*resource).clone());let group_id:Arc<str>=Arc::from(group_id);
            for &i in batch{let route=report.recipients[i].route.clone();let service=self.clone();
                let compact=compact_kind&&report.recipients[i].compact;
                let bytes=if compact{compact_bytes.clone()}else{json.clone()};
                let group_id=group_id.clone();let resource=resource.clone();let owner=report.owner.clone();let local=report.local.clone();
                sends.spawn(async move{(i,if let Some(bytes)=bytes{service.live_send_one(&route,&local,owner.as_deref(),&group_id,&resource,bytes,requires_scope,compact).await}else{false})});
            }
            while let Some(result)=sends.join_next().await{
                if let Ok((i,ok))=result{pending.remove(&i);report.recipients[i].failed|=!ok;sent|=ok;}
            }
            for i in pending{report.recipients[i].failed=true;}
        }
        if sent{Ok(())}else{Err("replication transport is unavailable".into())}
    }
    async fn reopen_exact_replay(&self,target:PeerReplayRequest){
        let Some(network)=self.network.as_ref()else{return};
        if self.peer_account_id(target.peer)!=target.account||!self.peer_is_trusted(target.peer).await||!self.resource_inventory_capability.supports(&target.peer,target.generation){return}
        let peer=target.peer;let generation=target.generation;
        self.peer_replays.enqueue(target,||network.is_current_generation(&peer,generation));
    }
    pub(super) async fn finish_live_report(&self,mut report:LiveReport,group_id:&str,resource:&ResourceRecord,send_completed:bool){
        if report.recipients.is_empty(){return}
        if !send_completed{for r in &mut report.recipients{r.failed=true;}}
        for r in &mut report.recipients{
            if let Some(job)=r.job.take(){if r.failed{self.live_receipt_tracker.cancel(&job)}else if !self.live_receipt_tracker.ready(&job){r.had_debt=true;}}
        }
        // One local-registry transition for actual known send failures, not a
        // write per recipient/chunk. Successful transport is still not proof.
        if self.debt_registry_available()&&report.recipients.iter().any(|r|r.failed){
            // Hash exact original metadata only on a known failed delivery;
            // successful live hot path adds no resource serialization/digest.
            let scope=report.owner.as_deref().and_then(|owner|Scope::new(&storage_id(&resource.key),owner,&InventoryScope::fingerprint(resource).ok()?,group_id));
            let mut state=self.state.lock().await;
            if state.local_public_key==report.local{
                let old=state.resource_recovery_debt.clone();let mut changed=false;
                let reason=if report.attempted{Reason::CommitUncertain}else{Reason::SemanticDeferred};
                for r in report.recipients.iter().filter(|r|r.failed){
                    if let Some(peer)=r.peer.as_ref(){
                        let result=if let Some(scope)=scope.as_ref(){state.resource_recovery_debt.record(peer,scope,reason)}else{state.resource_recovery_debt.record_peer_inventory(peer,reason)};
                        if let Ok(v)=result{changed|=v;}
                    }
                }
                let _=self.persist_debt_change(&mut state,changed.then_some(old),false);
            }
        }
        for r in &report.recipients{
            if let Some(generation)=r.route.generation(){
                if r.failed{self.set_inventory_health(r.route.peer(),generation,r.route.account(),Some(centeral_sdk::protocol::ResourceInventoryStatus::Deferred)).await;}
                // Reopen only this actual selected resource event and matching
                // compatible authenticated generation; not duplicate Hello/idle.
                if ((r.failed&&report.attempted)||r.had_debt)&&self.resource_inventory_capability.supports(&r.route.peer(),generation)
                    &&self.network.as_ref().is_some_and(|n|n.is_current_generation(&r.route.peer(),generation))
                    &&self.peer_account_id(r.route.peer())==r.route.account(){
                    let permitted={let state=self.state.lock().await;
                        state.resources.iter().any(|x|x==resource)&&!state.pending_resource_deletions.contains(&resource.key)
                        &&(linked_device_for_account(&state,r.route.peer(),r.route.account())||(!account_only_resource(resource)&&state.groups.iter().any(|g|g.id==group_id&&outbound_group(g,&state.local_public_key,r.route.account(),&resource.key))))};
                    if permitted{
                        let target=PeerReplayRequest{peer:r.route.peer(),generation,account:r.route.account().into(),sessions:false};
                        if r.failed{self.reopen_exact_replay(target).await;}
                        else{self.schedule_folded_live_debt(target,&report.local).await;}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod group_authority_tests{
    use super::*;
    #[test]
    fn accepted_replica_burst_folds_but_actual_repair_is_immediate() {
        assert_eq!(ReopenCadence::accepted_replica(false),ReopenCadence::Folded);
        assert_eq!(ReopenCadence::accepted_replica(true),ReopenCadence::Immediate);
    }
    #[test]
    fn outbound_authority_requires_same_group_local_writer_not_remote_writer(){
        let local="11".repeat(32);let remote="22".repeat(32);
        let key=ResourceKey{app_id:"synthetic.app".into(),resource_id:"resource".into()};
        let mut group=GroupRecord{id:"one".into(),name:"Synthetic".into(),created_at:0,resources:vec![key.clone()],members:vec![
            GroupMember{public_key:local.clone(),role:GroupRole::Member},GroupMember{public_key:remote.clone(),role:GroupRole::Spectator},
        ]};
        assert!(outbound_group(&group,&local,&remote,&key));
        group.members[0].role=GroupRole::Spectator;assert!(!outbound_group(&group,&local,&remote,&key));
        let mut other=group.clone();other.id="two".into();other.members[0].role=GroupRole::Admin;
        assert!(outbound_group(&other,&local,&remote,&key));assert!(!outbound_group(&group,&local,&remote,&key));
        other.members.push(GroupMember{public_key:local.clone(),role:GroupRole::Admin});assert!(!outbound_group(&other,&local,&remote,&key));
        group.members.remove(0);assert!(!outbound_group(&group,&local,&remote,&key));
    }
}
