//! Dedicated metadata-only enrollment control. No credential/key/payload/data
//! grant. Production activation is intentionally impossible until real tests
//! and the Android SDK policy bridge qualify. The actual Handler and peer
//! transport dispatch are exercised only by an explicit isolated libtest.
use super::*;
use centeral_sdk::protocol::{
    EnrollmentAdmissionV1, EnrollmentControlRequestV1 as Command,
    EnrollmentControlResponseV1 as Reply,
    EnrollmentLocalRoleV1 as Role, EnrollmentProposalV1 as Proposal,
    EnrollmentReceiptV1 as ControlReceipt, EnrollmentReviewPhaseV1 as ReviewPhase,
    EnrollmentDormantRetirementV1 as DormantReceipt,
};
use std::sync::{Mutex as StdMutex, Weak};
pub(in crate::service) mod records;

pub(in crate::service) const POLICY_PROTOCOL:&str="centeral.enrollment-control.v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub(super) proposal:Proposal,
    #[serde(deserialize_with="required_option")]
    pub(super) peer_review:Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag="kind",rename_all="snake_case",deny_unknown_fields)]
pub(in crate::service) enum Wire {
    Offer { proposal:Proposal },
    Accepted { proposal:Proposal, responder_review:String },
    Retired { proposal:Proposal },
}
impl Wire {
    fn proposal(&self)->&Proposal{
        match self{
            Self::Offer{proposal}|Self::Accepted{proposal,..}|Self::Retired{proposal}=>proposal,
        }
    }
}

#[derive(Clone)]
struct Pending { proposal:Proposal, generation:u64, owner:OwnerStamp, withdrawn:bool }
#[derive(Default)]
struct Transient {
    lanes:BTreeMap<String,records::Entry>,
    pending:BTreeMap<String,Pending>,
    owners:BTreeMap<String,Weak<local_integration::Owner>>,
}
#[derive(Default)]
pub(in crate::service) struct Runtime {
    record_capability:tcp_v2_capabilities::Capabilities,
    capability:tcp_v2_capabilities::Capabilities,
    transient:StdMutex<Transient>,
    owner_epoch_uncertain:std::sync::atomic::AtomicBool,
    #[cfg(test)]
    enabled:std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_next_barrier:std::sync::atomic::AtomicBool,
}
impl Runtime {
    pub(in crate::service) fn records_enabled(&self)->bool {
        // A qualified app actor and platform grant implementation are still
        // required before advertising the record capability in production.
        cfg!(test) && self.enabled()
    }
    pub(in crate::service) fn record_hello(&self,peer:[u8;32],generation:u64,supported:bool){
        self.record_capability.record_authenticated(peer,generation,self.records_enabled()&&supported);
    }
    pub(in crate::service) fn enabled(&self)->bool{
        #[cfg(test)]
        {return self.enabled.load(std::sync::atomic::Ordering::Acquire)
            && !self.owner_epoch_uncertain.load(std::sync::atomic::Ordering::Acquire);}
        #[cfg(not(test))]
        {false}
    }
    #[cfg(test)]
    pub(in crate::service) fn enable_private_fixture(&self){
        self.enabled.store(true,std::sync::atomic::Ordering::Release);
    }
    #[cfg(test)]
    pub(in crate::service) fn fail_next_private_barrier(&self){
        self.fail_next_barrier.store(true,std::sync::atomic::Ordering::Release);
    }
    fn durability_barrier(&self,path:&Path)->Result<(),String>{
        #[cfg(test)]
        if self.fail_next_barrier.swap(false,std::sync::atomic::Ordering::AcqRel){
            // Deterministic uncertainty after a real registry rename, not a
            // claim that the actual filesystem sync failed.
            return Err("synthetic enrollment directory barrier uncertainty".into());
        }
        sync_service_state_directory(path)
    }
    pub(in crate::service) fn hello(&self,peer:[u8;32],generation:u64,supported:bool){
        self.capability.record_authenticated(peer,generation,self.enabled()&&supported);
    }
    pub(in crate::service) fn disconnect(&self,peer:&[u8;32],generation:u64){
        self.capability.disconnect(peer,generation);
        self.record_capability.disconnect(peer,generation);
        let peer=hex::encode(peer);
        if let Ok(mut transient)=self.transient.lock(){
            transient.pending.retain(|_,p|p.generation!=generation||p.proposal.initiator_device!=peer);
            transient.lanes.retain(|_,e|e.peer!=peer||e.generation!=generation);
        }
    }
}

pub(super) fn proposal_valid(p:&Proposal)->bool{
    valid_pairing_generation(&p.id)&&p.operation.is_valid()&&validate_app_id(&p.app_id)
        &&validate_public_key(&p.initiator_device).is_ok()&&validate_public_key(&p.responder_device).is_ok()
        &&p.initiator_device!=p.responder_device
}
pub(super) fn binding_valid(id:&str,row:&ReservedRow,b:&Binding)->bool{
    let p=&b.proposal;
    if !proposal_valid(p)||p.id!=id||p.app_id!=row.owner.app_id
        ||b.peer_review.as_ref().is_some_and(|v|!valid_pairing_generation(v)){return false;}
    match row.direction{
        Direction::Outgoing=>p.initiator_device==row.owner.local_device
            &&p.responder_device==row.peer_device&&row.operation.as_ref()==Some(&p.operation)
            &&match row.phase{Phase::Requested=>b.peer_review.is_none(),Phase::Open=>b.peer_review.is_some(),Phase::Closed=>true},
        Direction::Incoming=>p.responder_device==row.owner.local_device
            &&p.initiator_device==row.peer_device&&row.operation.is_none()&&b.peer_review.is_none()
            &&row.phase!=Phase::Requested,
    }
}
fn capture_owner(svc:&CenteralService,s:&ServiceState,app:&str)->Option<OwnerStamp>{
    if !exact_pairing_owner(s,&s.local_public_key,&s.current_device_id)
        ||(!s.pairing_owner_generation.is_empty()&&!valid_pairing_generation(&s.pairing_owner_generation)){return None;}
    let registration=svc.app_registration_binding(s,app).ok().flatten()?;
    registration.validate_for(app).ok()?;
    if !CenteralService::app_accepts_protocol(s,app,POLICY_PROTOCOL){return None;}
    Some(OwnerStamp{account:s.local_public_key.clone(),local_device:s.current_device_id.clone(),owner_epoch:s.pairing_owner_generation.clone(),
        provider_instance:registration.provider_instance,app_id:app.into(),registration_revision:registration.registration_revision})
}
fn owner_stamp(svc:&CenteralService,s:&ServiceState,app:&str)->Option<OwnerStamp>{
    let owner=capture_owner(svc,s,app)?;
    valid_pairing_generation(&owner.owner_epoch).then_some(owner)
}
fn capability_route(svc:&CenteralService,s:&ServiceState,peer:[u8;32])->Option<PeerReplayRequest>{
    if !svc.enrollment_control.enabled(){return None;}
    let target=svc.own_device_route(s,peer)?;
    if hex::encode(peer)==s.current_device_id || !svc.enrollment_control.capability.supports(&peer,target.generation){return None;}
    Some(target)
}
fn incoming_route(svc:&CenteralService,s:&ServiceState,peer:[u8;32])->Option<PeerReplayRequest>{
    let target=capability_route(svc,s,peer)?;
    (svc.peer_event_generation==Some((peer,target.generation))).then_some(target)
}
fn local_capture(svc:&CenteralService,s:&ServiceState,app:&str,peer:[u8;32],role:Role,
    revision:Option<u64>)->Option<EnrollmentAdmissionV1>{
    // BetterMail's exact actual local reviewed registration owner is a
    // prerequisite in addition to the existing typed provider/peer grant.
    // Metadata, generic OS-user app label, or a new owner cannot activate it.
    if app==super::super::bettermail_registration::APP &&
        svc.bettermail_registration.current_original(svc,s).is_none(){return None;}
    let stamp=capture_owner(svc,s,app)?;
    let route=capability_route(svc,s,peer)?;
    Some(EnrollmentAdmissionV1{account:stamp.account,local_device:stamp.local_device,owner_epoch:stamp.owner_epoch,
        provider_instance:stamp.provider_instance,app_id:stamp.app_id,registration_revision:stamp.registration_revision,
        peer_device:hex::encode(peer),peer_transport_generation:route.generation,local_policy_revision:revision,role})
}
fn expected_owner(a:&EnrollmentAdmissionV1)->OwnerStamp{
    OwnerStamp{account:a.account.clone(),local_device:a.local_device.clone(),owner_epoch:a.owner_epoch.clone(),
        provider_instance:a.provider_instance.clone(),app_id:a.app_id.clone(),registration_revision:a.registration_revision.clone()}
}
fn current_admission<'a>(svc:&'a CenteralService,s:&ServiceState,app:&str,a:&EnrollmentAdmissionV1)
    ->Result<local_integration::ActivePackageGrant<'a>,String>{
    let peer=decode_public_key(&a.peer_device)?;
    let guard=local_integration::enrollment_control_grant(svc,s,app,&a.peer_device,a.role)?;
    if !valid_pairing_generation(&a.owner_epoch)||local_capture(svc,s,app,peer,a.role,guard.revision()).as_ref()!=Some(a){return Err("enrollment admission changed".into());}
    Ok(guard)
}
fn package(svc:&CenteralService,revision:Option<u64>)->Option<OriginalPackage>{
    svc.local_package_principal.clone().zip(revision).map(|(principal,policy_revision)|OriginalPackage{principal,policy_revision})
}
fn exact_package(svc:&CenteralService,row:&ReservedRow,revision:Option<u64>)->bool{
    row.package==package(svc,revision)
    &&(svc.local_package_principal.is_some()==revision.is_some())
}
fn transaction<T,G>(svc:&CenteralService,s:&mut ServiceState,guard:G,id:&str,
    mutate:impl FnOnce(&mut ReservedRegistry)->Result<T,String>)->Result<T,String>{
    let before=s.session_routes.reserved.clone();
    let value=mutate(&mut s.session_routes.reserved).and_then(|v|{
        if !s.session_routes.reserved.valid_shape(){return Err("invalid enrollment storage".into());}
        svc.persist_with_commit_guard(s,guard)?;Ok(v)
    });
    let value=match value{Ok(v)=>v,Err(error)=>{s.session_routes.reserved=before;return Err(error);}};
    // Registry rename is already authoritative. Existing persist warns if
    // directory sync fails; enrollment must explicitly qualify durability.
    // Never pretend the rename was rolled back or release a live authority
    // if this barrier fails. Startup never restores a live lease.
    prove_row_durability(svc,s,id)?;
    Ok(value)
}
// Always called with the actual state lock held. A restored row or an
// explicitly uncertain rename needs a strict directory barrier before any
// terminal/reconciliation receipt. No registry rewrite or live lease refresh.
fn prove_row_durability(svc:&CenteralService,s:&mut ServiceState,id:&str)->Result<(),String>{
    let row=s.session_routes.reserved.rows.get_mut(id).ok_or("enrollment row absent")?;
    match svc.enrollment_control.durability_barrier(&svc.base_path){
        Ok(())=>{row.durability_proven=true;Ok(())}
        Err(error)=>{row.blocked=true;row.durability_proven=false;Err(error)}
    }
}
fn ensure_row_durability(svc:&CenteralService,s:&mut ServiceState,id:&str)->Result<(),String>{
    if s.session_routes.reserved.rows.get(id).is_some_and(|row|row.durability_proven){return Ok(());}
    prove_row_durability(svc,s,id)
}
fn receipt(id:&str,row:&ReservedRow,a:&EnrollmentAdmissionV1)->Option<ControlReceipt>{
    let binding=row.control.as_ref()?;
    if binding.proposal.id!=id{return None;}
    Some(ControlReceipt{admission:a.clone(),proposal:binding.proposal.clone(),local_review_revision:row.review_revision.clone(),
        peer_review_revision:binding.peer_review.clone(),phase:match(row.direction,row.phase){
            (_,Phase::Closed)=>ReviewPhase::Retired,
            (Direction::Outgoing,Phase::Requested)=>ReviewPhase::Offered,
            (Direction::Outgoing,Phase::Open)=>ReviewPhase::PeerAccepted,
            (Direction::Incoming,Phase::Open)=>ReviewPhase::LocalAccepted,
            _=>return None,
        }})
}
fn row_identity(row:&ReservedRow,a:&EnrollmentAdmissionV1)->bool{
    row.owner==expected_owner(a)&&row.peer_device==a.peer_device
        &&row.package.as_ref().map(|p|p.policy_revision)==a.local_policy_revision
        &&matches!((row.direction,a.role),(Direction::Outgoing,Role::Initiator)|(Direction::Incoming,Role::Responder))
}
fn row_current(svc:&CenteralService,row:&ReservedRow,a:&EnrollmentAdmissionV1,revision:Option<u64>)->bool{
    row_identity(row,a)&&row.live_generation==Some(a.peer_transport_generation)
        &&!row.blocked&&row.durability_proven&&exact_package(svc,row,revision)&&row.phase!=Phase::Closed
}
fn retain_owner(svc:&CenteralService,state:&ServiceState,id:&str)->Result<(),String>{
    let mut runtime=svc.enrollment_control.transient.lock().map_err(|_|"enrollment runtime unavailable")?;
    runtime.owners.retain(|id,owner|owner.strong_count()>0&&state.session_routes.reserved.rows.get(id).is_some_and(|row|row.phase!=Phase::Closed));
    if let Some(owner)=svc.local_package_owner.as_ref(){
        if runtime.owners.len()>=MAX_RESERVED_ROWS&&!runtime.owners.contains_key(id){return Err("enrollment owner capacity".into());}
        runtime.owners.insert(id.into(),Arc::downgrade(owner));
    }
    Ok(())
}
fn original_caller(svc:&CenteralService,id:&str,row:&ReservedRow)->Option<CenteralService>{
    let mut caller=svc.clone();
    caller.local_package_principal=None;caller.local_package_owner=None;caller.local_package_cleanup=false;
    if let Some(p)=&row.package{
        let runtime=svc.enrollment_control.transient.lock().ok()?;
        caller.local_package_owner=Some(runtime.owners.get(id)?.upgrade()?);
        caller.local_package_principal=Some(p.principal.clone());
    }
    Some(caller)
}
fn row_admission(svc:&CenteralService,s:&ServiceState,row:&ReservedRow,role:Role)->Option<EnrollmentAdmissionV1>{
    local_capture(svc,s,&row.owner.app_id,decode_public_key(&row.peer_device).ok()?,role,row.package.as_ref().map(|p|p.policy_revision))
}

// All sends are scoped to one exact live receipt/transport. No generic
// send_transport_frame or legacy route; queue reserve is outside state/slot.
const SEND_NOT_ENQUEUED:&str="enrollment_send_not_enqueued";
const SEND_UNCERTAIN:&str="enrollment_send_uncertain";
const SEND_DEADLINE:std::time::Duration=std::time::Duration::from_secs(20);
async fn bounded_send<F:std::future::Future<Output=Result<(),String>>>(committed:&std::sync::atomic::AtomicBool,
    deadline:std::time::Duration,work:F)->Result<(),String>{
    match tokio::time::timeout(deadline,work).await{
        Ok(Ok(()))=>Ok(()),
        _ if committed.load(std::sync::atomic::Ordering::Acquire)=>Err(SEND_UNCERTAIN.into()),
        _=>Err(SEND_NOT_ENQUEUED.into()),
    }
}
async fn send(svc:&CenteralService,a:&EnrollmentAdmissionV1,expected:&ControlReceipt,wire:Wire)->Result<(),String>{
    let committed=std::sync::atomic::AtomicBool::new(false);
    bounded_send(&committed,SEND_DEADLINE,send_inner(svc,a,expected,wire,&committed)).await
}
async fn send_inner(svc:&CenteralService,a:&EnrollmentAdmissionV1,expected:&ControlReceipt,wire:Wire,
    committed:&std::sync::atomic::AtomicBool)->Result<(),String>{
    let correct_phase=match &wire{
        Wire::Offer{..}=>a.role==Role::Initiator&&expected.phase==ReviewPhase::Offered,
        Wire::Accepted{responder_review,..}=>a.role==Role::Responder&&expected.phase==ReviewPhase::LocalAccepted
            &&responder_review==&expected.local_review_revision,
        Wire::Retired{..}=>expected.phase==ReviewPhase::Retired,
    };
    if !correct_phase||expected.proposal!=*wire.proposal(){return Err("enrollment frame identity mismatch".into());}
    let peer=decode_public_key(&a.peer_device)?;
    let frame=PeerFrame::EnrollmentControlV1{control:wire};
    let (bytes,_permit)=svc.serialize_peer_value(&frame,"enrollment frame too large").await?;
    let network=svc.network.as_ref().ok_or("enrollment network unavailable")?;
    let reservation=network.reserve_shared(peer,Some(a.peer_transport_generation),bytes).await?;
    let pending={
        let s=svc.state.lock().await;
        let guard=current_admission(svc,&s,&a.app_id,a)?;
        let row=s.session_routes.reserved.rows.get(&expected.proposal.id).ok_or("enrollment row missing")?;
        let terminal=expected.phase==ReviewPhase::Retired && row.phase==Phase::Closed
            && !row.blocked && row.durability_proven && row_identity(row,a) && exact_package(svc,row,guard.revision());
        if !(terminal||row_current(svc,row,a,guard.revision()))||receipt(&expected.proposal.id,row,a).as_ref()!=Some(expected){
            return Err("enrollment receipt changed".into());
        }
        let accounts=svc.peer_accounts.read().unwrap_or_else(|e|e.into_inner());
        let target=PeerReplayRequest{peer,generation:a.peer_transport_generation,account:a.account.clone(),sessions:false};
        if !own_device_generation_authorized(&s,&target,accounts.get(&peer),svc.file_payload_received_hello.observed(&peer))
            ||!svc.enrollment_control.capability.supports(&peer,target.generation){return Err("enrollment route changed".into());}
        let pending=reservation.commit()?;
        // Synchronous enqueue and this observation have no intervening await.
        // A later timeout does not retract the admitted frame.
        committed.store(true,std::sync::atomic::Ordering::Release);
        drop(guard);pending
    };
    pending.wait().await
}

// This rare operation-specific future is boxed at its own construction
// boundary; the already-large ordinary Handler does not grow an inline
// enrollment state for every unrelated request.
#[inline(never)]
pub(in crate::service) fn handle<'a>(svc:&'a CenteralService,app:&'a str,command:Command)
    ->std::pin::Pin<Box<dyn std::future::Future<Output=Response>+Send+'a>>{
    Box::pin(async move{
        if !svc.enrollment_control.enabled(){return rejected("enrollment_control","enrollment control is unavailable");}
        match request(svc,app,command).await{
            Ok(reply)=>Response::EnrollmentControlV1(reply),
            Err(error) if error==SEND_NOT_ENQUEUED=>rejected(SEND_NOT_ENQUEUED,"enrollment frame not enqueued; original durable review may exist"),
            Err(error) if error==SEND_UNCERTAIN=>rejected(SEND_UNCERTAIN,"enrollment frame was enqueued; outcome uncertain, do not retry automatically"),
            Err(_)=>rejected("enrollment_control","enrollment control was denied or is uncertain"),
        }
    })
}

async fn request(svc:&CenteralService,app:&str,command:Command)->Result<Reply,String>{
    match command {
        Command::Capture{peer_device,role}=>{
            let s=svc.state.lock().await;
            let guard=local_integration::enrollment_control_grant(svc,&s,app,&peer_device,role)?;
            let a=local_capture(svc,&s,app,decode_public_key(&peer_device)?,role,guard.revision()).ok_or("enrollment unavailable")?;
            Ok(Reply::Admission(a))
        }
        Command::PrepareOwner{expected:a}=>{
            // Explicit local preparation for legacy previously paired owners
            // with no durable epoch. Nothing remote can perform this write.
            // The caller's exact captured identity and original package slot
            // are checked before the existing epoch initialization helper.
            let mut s=svc.state.lock().await;
            let peer=decode_public_key(&a.peer_device)?;
            let guard=local_integration::enrollment_control_grant(svc,&s,app,&a.peer_device,a.role)?;
            if local_capture(svc,&s,app,peer,a.role,guard.revision()).as_ref()!=Some(&a){return Err("enrollment owner changed".into());}
            if valid_pairing_generation(&a.owner_epoch){return Ok(Reply::Admission(a));}
            let (_,previous)=prepare_exact_owner_epoch(&mut s).ok_or("enrollment owner unavailable")?;
            if let Err(error)=svc.persist_with_commit_guard(&s,guard){
                rollback_prepared_owner_epoch(&mut s,previous);return Err(error);
            }
            if let Err(error)=svc.enrollment_control.durability_barrier(&svc.base_path){
                svc.enrollment_control.owner_epoch_uncertain.store(true,std::sync::atomic::Ordering::Release);
                return Err(error);
            }
            let guard=local_integration::enrollment_control_grant(svc,&s,app,&a.peer_device,a.role)?;
            let fresh=local_capture(svc,&s,app,peer,a.role,guard.revision()).ok_or("enrollment owner unavailable")?;
            let mut expected=a;expected.owner_epoch=fresh.owner_epoch.clone();
            if expected!=fresh||!valid_pairing_generation(&fresh.owner_epoch){return Err("enrollment owner changed".into());}
            Ok(Reply::Admission(fresh))
        }
        Command::Pending{expected:a}=>{
            let s=svc.state.lock().await;
            let _guard=current_admission(svc,&s,app,&a)?;
            if a.role!=Role::Responder{return Err("not responder".into());}
            let runtime=svc.enrollment_control.transient.lock().map_err(|_|"enrollment runtime unavailable")?;
            let proposals=runtime.pending.values().filter(|p|!p.withdrawn&&pending_matches(p,&a)
                &&!s.session_routes.reserved.rows.contains_key(&p.proposal.id)).map(|p|p.proposal.clone()).collect();
            Ok(Reply::Pending(proposals))
        }
        Command::Offer{expected:a,operation,direction}=>{
            if a.role!=Role::Initiator||!operation.is_valid(){return Err("invalid enrollment offer".into());}
            let r={
                let mut s=svc.state.lock().await;
                let guard=current_admission(svc,&s,app,&a)?;
                if let Some(n)=s.session_routes.reserved.namespace(app,&operation.namespace){
                    if operation.sequence<=n.retired_through{return Err("enrollment operation retired".into());}
                    if let Some(id)=n.sessions.get(&operation.sequence){
                        let row=s.session_routes.reserved.rows.get(id).ok_or("enrollment operation missing")?;
                        let r=receipt(id,row,&a).ok_or("enrollment operation not control")?;
                        if row_current(svc,row,&a,guard.revision())&&r.proposal.direction==direction{return Ok(Reply::Receipt(r));}
                        return Err("enrollment operation changed".into());
                    }
                }
                let id=new_id();
                let proposal=Proposal{id:id.clone(),app_id:app.into(),initiator_device:a.local_device.clone(),
                    responder_device:a.peer_device.clone(),operation:operation.clone(),direction};
                let row=ReservedRow{owner:expected_owner(&a),peer_device:a.peer_device.clone(),direction:Direction::Outgoing,
                    phase:Phase::Requested,created_at:unix_millis(),review_revision:new_id(),operation:Some(operation.clone()),
                    package:package(svc,guard.revision()),control:Some(Binding{proposal,peer_review:None}),
                    live_generation:Some(a.peer_transport_generation),blocked:false,durability_proven:false};
                let r=receipt(&id,&row,&a).ok_or("enrollment receipt invalid")?;
                retain_owner(svc,&s,&id)?;
                transaction(svc,&mut s,guard,&id,|store|{
                    if store.rows.len()>=MAX_RESERVED_ROWS||store.rows.contains_key(&id){return Err("enrollment capacity".into());}
                    let idx=if let Some(i)=store.namespaces.iter().position(|n|n.app_id==app&&n.namespace==operation.namespace){i}
                    else{
                        if store.namespaces.len()>=MAX_RESERVED_NAMESPACES||store.namespaces.iter().filter(|n|n.app_id==app).count()>=MAX_RESERVED_PER_APP_NAMESPACES{return Err("enrollment capacity".into());}
                        store.namespaces.push(ReservedNamespace{app_id:app.into(),namespace:operation.namespace.clone(),retired_through:0,sessions:BTreeMap::new()});
                        store.namespaces.len()-1
                    };
                    let n=&mut store.namespaces[idx];
                    if operation.sequence<=n.retired_through||n.sessions.contains_key(&operation.sequence){return Err("enrollment operation retired".into());}
                    n.sessions.insert(operation.sequence,id.clone());store.rows.insert(id.clone(),row);Ok(r)
                })?
            };
            send(svc,&a,&r,Wire::Offer{proposal:r.proposal.clone()}).await?;
            Ok(Reply::Receipt(r))
        }
        Command::Accept{expected:a,proposal}=>{
            if a.role!=Role::Responder||!proposal_valid(&proposal){return Err("invalid enrollment review".into());}
            let r={
                let mut s=svc.state.lock().await;
                let guard=current_admission(svc,&s,app,&a)?;
                if let Some(row)=s.session_routes.reserved.rows.get(&proposal.id){
                    if row_current(svc,row,&a,guard.revision())&&row.direction==Direction::Incoming&&row.phase==Phase::Open
                        &&row.control.as_ref().is_some_and(|b|b.proposal==proposal){
                        return Ok(Reply::Receipt(receipt(&proposal.id,row,&a).ok_or("enrollment receipt invalid")?));
                    }
                    return Err("enrollment review already consumed".into());
                }
                let p=svc.enrollment_control.transient.lock().map_err(|_|"enrollment runtime unavailable")?
                    .pending.get(&proposal.id).cloned().ok_or("enrollment review absent")?;
                if p.withdrawn||p.proposal!=proposal||!pending_matches(&p,&a){return Err("enrollment review changed".into());}
                let id=proposal.id.clone();
                if s.session_routes.reserved.rows.contains_key(&id)
                    ||s.session_routes.reserved.rows.values().any(|row|row.direction==Direction::Incoming
                        &&row.control.as_ref().is_some_and(|b|b.proposal.app_id==app&&b.proposal.initiator_device==a.peer_device&&b.proposal.operation==proposal.operation)){
                    return Err("enrollment review already consumed".into());
                }
                let row=ReservedRow{owner:expected_owner(&a),peer_device:a.peer_device.clone(),direction:Direction::Incoming,
                    phase:Phase::Open,created_at:unix_millis(),review_revision:new_id(),operation:None,
                    package:package(svc,guard.revision()),control:Some(Binding{proposal,peer_review:None}),
                    live_generation:Some(a.peer_transport_generation),blocked:false,durability_proven:false};
                let r=receipt(&id,&row,&a).ok_or("enrollment receipt invalid")?;
                retain_owner(svc,&s,&id)?;
                let result=transaction(svc,&mut s,guard,&id,|store|{
                    if store.rows.len()>=MAX_RESERVED_ROWS||store.rows.contains_key(&id){return Err("enrollment capacity".into());}
                    store.rows.insert(id.clone(),row);Ok(r)
                })?;
                svc.enrollment_control.transient.lock().map_err(|_|"enrollment runtime unavailable")?.pending.remove(&id);
                result
            };
            send(svc,&a,&r,Wire::Accepted{proposal:r.proposal.clone(),responder_review:r.local_review_revision.clone()}).await?;
            Ok(Reply::Receipt(r))
        }
        Command::Status{expected:a,id}=>{
            let mut s=svc.state.lock().await;let guard=current_admission(svc,&s,app,&a)?;
            let row=s.session_routes.reserved.rows.get(&id).ok_or("enrollment absent")?;
            let terminal=row.phase==Phase::Closed&&row_identity(row,&a)&&exact_package(svc,row,guard.revision());
            if !terminal&&!row_current(svc,row,&a,guard.revision()){return Err("enrollment changed".into());}
            if terminal{ensure_row_durability(svc,&mut s,&id)?;}
            Ok(Reply::Receipt(receipt(&id,&s.session_routes.reserved.rows[&id],&a).ok_or("enrollment receipt invalid")?))
        }
        Command::Retire{receipt:expected}=>{
            // Exact local retirement is allowed even after account/grant
            // loss, but a replaced package or stale receipt cannot close
            // another row. Retired is always LOCAL, not remote delivery.
            let a=expected.admission.clone();
            let id=expected.proposal.id.clone();
            let r={
                let mut s=svc.state.lock().await;
                let row=s.session_routes.reserved.rows.get(&id).ok_or("enrollment absent")?;
                if app!=a.app_id||a.peer_transport_generation==0||!row_identity(row,&a)||receipt(&id,row,&a).as_ref()!=Some(&expected)
                    ||row.live_generation.is_some_and(|g|g!=a.peer_transport_generation)
                    ||svc.local_package_cleanup||row.package.as_ref().map(|p|&p.principal)!=svc.local_package_principal.as_ref()
                {return Err("enrollment retirement changed".into());}
                if row.phase==Phase::Closed{
                    ensure_row_durability(svc,&mut s,&id)?;
                    return Ok(Reply::Receipt(expected));
                }
                let result=transaction(svc,&mut s,(),&id,|store|{
                    let row=store.rows.get_mut(&id).ok_or("enrollment absent")?;
                    row.phase=Phase::Closed;row.live_generation=None;row.blocked=false;
                    receipt(&id,row,&a).ok_or("enrollment receipt invalid".into())
                });
                if result.is_err(){if let Some(row)=s.session_routes.reserved.rows.get_mut(&id){row.blocked=true;}}
                else if let Ok(mut runtime)=svc.enrollment_control.transient.lock(){runtime.owners.remove(&id);runtime.pending.remove(&id);runtime.lanes.remove(&id);}
                result?
            };
            // Best-effort notification only if original local grant and
            // transport still exist. Local receipt never claims remote ack.
            let _=send(svc,&a,&r,Wire::Retired{proposal:r.proposal.clone()}).await;
            Ok(Reply::Receipt(r))
        }
        Command::LookupOperation{original,operation,direction}=>{
            if original.role!=Role::Initiator || !operation.is_valid(){return Err("invalid enrollment lookup".into());}
            let s=svc.state.lock().await;
            let id=s.session_routes.reserved.namespace(app,&operation.namespace)
                .and_then(|ns|ns.sessions.get(&operation.sequence)).ok_or("enrollment operation absent")?;
            live_lookup(svc,&s,app,&original,id,|p|p.operation==operation && p.direction==direction)
        }
        Command::LookupReview{original,proposal}=>{
            if original.role!=Role::Responder || !proposal_valid(&proposal){return Err("invalid enrollment lookup".into());}
            let s=svc.state.lock().await;
            live_lookup(svc,&s,app,&original,&proposal.id,|p|p==&proposal)
        }
        Command::RecoverOperation{original,operation}=>recover_operation(svc,app,original,operation).await,
        Command::RecoverReview{original,proposal}=>Box::pin(recover_review(svc,app,original,proposal)).await,
        Command::RetireRecovered{receipt}=>retire_recovered(svc,app,receipt).await,
    }
}
// Only a durable active row can answer a lost reply. Never consult pending
// offers, refresh a lease, mutate a namespace or enqueue a frame.
fn live_lookup(svc:&CenteralService,s:&ServiceState,app:&str,a:&EnrollmentAdmissionV1,
    id:&str,exact:impl FnOnce(&Proposal)->bool)->Result<Reply,String>{
    if a.app_id!=app || a.peer_transport_generation==0{return Err("invalid enrollment admission".into());}
    let guard=current_admission(svc,s,app,a)?;
    let row=s.session_routes.reserved.rows.get(id).ok_or("enrollment absent")?;
    if !row_current(svc,row,a,guard.revision())
        || !row.control.as_ref().is_some_and(|b|binding_valid(id,row,b)&&exact(&b.proposal)){
        return Err("enrollment lookup unavailable".into());
    }
    receipt(id,row,a).map(Reply::Receipt).ok_or("enrollment receipt absent".into())
}
fn pending_matches(p:&Pending,a:&EnrollmentAdmissionV1)->bool{
    p.proposal.app_id==a.app_id&&p.proposal.initiator_device==a.peer_device&&p.proposal.responder_device==a.local_device
        &&p.generation==a.peer_transport_generation&&p.owner==expected_owner(a)
}
fn retain_pending_lifetime(svc:&CenteralService,s:&ServiceState,runtime:&mut Transient){
    // A replacement registration cannot refresh a stale local review or
    // erase a negative receipt. Only actual owner/provider lifetime change
    // or the exact transport disconnect clears its bounded replay marker.
    runtime.pending.retain(|_,p|p.owner.account==s.local_public_key&&p.owner.local_device==s.current_device_id
        &&p.owner.owner_epoch==s.pairing_owner_generation&&p.owner.provider_instance==svc.persistent_forward_instance);
    for p in runtime.pending.values_mut(){
        if !p.withdrawn&&owner_stamp(svc,s,&p.owner.app_id).as_ref()!=Some(&p.owner){p.withdrawn=true;}
    }
}

// Reconciliation is local metadata only; no route/capability required
// for a restored dormant row. The original Provider instance must match
// the saved row, while today's local owner epoch/device and registration
// must match the original (a new Provider instance itself is expected).
fn recovery_owner_current(svc:&CenteralService,s:&ServiceState,row:&ReservedRow,app:&str)->bool{
    let Some(current)=owner_stamp(svc,s,app)else{return false;};
    row.owner.account==current.account
        &&row.owner.local_device==current.local_device&&row.owner.owner_epoch==current.owner_epoch
        &&row.owner.app_id==current.app_id&&row.owner.registration_revision==current.registration_revision
}
fn dormant_row(svc:&CenteralService,s:&ServiceState,row:&ReservedRow)->bool{
    row.phase==Phase::Closed||row.blocked||row.live_generation.is_none()
        ||row.owner.provider_instance!=svc.persistent_forward_instance
        ||decode_public_key(&row.peer_device).ok().and_then(|peer|capability_route(svc,s,peer))
            .is_none_or(|route|Some(route.generation)!=row.live_generation)
}
fn dormant_receipt(row:&ReservedRow)->Option<DormantReceipt>{
    let binding=row.control.as_ref()?;
    if !binding_valid(&binding.proposal.id,row,binding){return None;}
    Some(DormantReceipt{account:row.owner.account.clone(),owner_epoch:row.owner.owner_epoch.clone(),
        original_provider_instance:row.owner.provider_instance.clone(),registration_revision:row.owner.registration_revision.clone(),
        original_local_policy_revision:row.package.as_ref().map(|p|p.policy_revision),proposal:binding.proposal.clone(),
        local_review_revision:row.review_revision.clone(),peer_review_revision:binding.peer_review.clone(),
        observed_phase:match (row.direction,row.phase){
            (_,Phase::Closed)=>ReviewPhase::Retired,
            (Direction::Outgoing,Phase::Requested)=>ReviewPhase::Offered,
            (Direction::Outgoing,Phase::Open)=>ReviewPhase::PeerAccepted,
            (Direction::Incoming,Phase::Open)=>ReviewPhase::LocalAccepted,
            (Direction::Incoming,Phase::Requested)=>return None,
        }})
}
fn recovery_grant<'a>(svc:&'a CenteralService,s:&ServiceState,app:&str,row:&ReservedRow)
    ->Result<local_integration::ActivePackageGrant<'a>,String>{
    if !recovery_owner_current(svc,s,row,app){return Err("enrollment reconciliation owner changed".into());}
    let role=match row.direction{Direction::Incoming=>Role::Responder,Direction::Outgoing=>Role::Initiator};
    let guard=local_integration::enrollment_control_grant(svc,s,app,&row.peer_device,role)?;
    if !exact_package(svc,row,guard.revision())||!dormant_row(svc,s,row){return Err("enrollment reconciliation unavailable".into());}
    Ok(guard)
}
// Restored rows have no retained generation. Only dormant metadata may
// tolerate that absence, never a mismatch with a generation still present.
fn recovery_generation_matches(retained:Option<u64>,original:u64)->bool{
    original!=0 && retained.is_none_or(|generation|generation==original)
}
async fn recover_operation(svc:&CenteralService,app:&str,original:EnrollmentAdmissionV1,
    operation:SessionOperationId)->Result<Reply,String>{
    if original.app_id!=app||original.role!=Role::Initiator||original.peer_transport_generation==0||!operation.is_valid(){
        return Err("invalid enrollment reconciliation".into());
    }
    let mut s=svc.state.lock().await;
    let n=s.session_routes.reserved.namespace(app,&operation.namespace).ok_or("enrollment operation absent")?;
    let id=n.sessions.get(&operation.sequence).ok_or("enrollment operation absent")?.clone();
    let row=s.session_routes.reserved.rows.get(&id).ok_or("enrollment row absent")?;
    if !row_identity(row,&original)||row.operation.as_ref()!=Some(&operation)
        ||!recovery_generation_matches(row.live_generation,original.peer_transport_generation){
        return Err("enrollment reconciliation identity changed".into());
    }
    let _guard=recovery_grant(svc,&s,app,row)?;
    // No live context or transport generation is returned. A strict
    // directory barrier qualifies visible retained metadata without rewrite.
    ensure_row_durability(svc,&mut s,&id)?;
    Ok(Reply::DormantRetirement(dormant_receipt(&s.session_routes.reserved.rows[&id]).ok_or("enrollment receipt absent")?))
}
async fn recover_review(svc:&CenteralService,app:&str,original:EnrollmentAdmissionV1,
    proposal:Proposal)->Result<Reply,String>{
    if original.app_id!=app || original.role!=Role::Responder || original.peer_transport_generation==0
        || proposal.app_id!=app || !proposal_valid(&proposal)
        || proposal.initiator_device!=original.peer_device || proposal.responder_device!=original.local_device {
        return Err("invalid enrollment review reconciliation".into());
    }
    // Incoming decisions have no local initiator operation namespace.
    // An inbox entry is never a durable acceptance.
    let mut s=svc.state.lock().await;
    let row=s.session_routes.reserved.rows.get(&proposal.id).ok_or("enrollment review absent")?;
    if !row_identity(row,&original) || row.direction!=Direction::Incoming
        || !recovery_generation_matches(row.live_generation,original.peer_transport_generation)
        || !row.control.as_ref().is_some_and(|binding|binding.proposal==proposal
            && binding_valid(&proposal.id,row,binding)) {
        return Err("enrollment review identity changed".into());
    }
    let _guard=recovery_grant(svc,&s,app,row)?;
    // A restored row cannot prove the old volatile transport generation.
    ensure_row_durability(svc,&mut s,&proposal.id)?;
    let receipt=dormant_receipt(&s.session_routes.reserved.rows[&proposal.id])
        .ok_or("enrollment review receipt absent")?;
    Ok(Reply::DormantRetirement(receipt))
}
async fn retire_recovered(svc:&CenteralService,app:&str,expected:DormantReceipt)->Result<Reply,String>{
    let id=expected.proposal.id.clone();
    let mut s=svc.state.lock().await;
    let row=s.session_routes.reserved.rows.get(&id).ok_or("enrollment row absent")?;
    if dormant_receipt(row).as_ref()!=Some(&expected){return Err("enrollment retirement identity changed".into());}
    let guard=recovery_grant(svc,&s,app,row)?;
    if row.phase==Phase::Closed{
        ensure_row_durability(svc,&mut s,&id)?;
        return Ok(Reply::DormantRetirement(expected));
    }
    let result=transaction(svc,&mut s,guard,&id,|store|{
        let row=store.rows.get_mut(&id).ok_or("enrollment row absent")?;
        row.phase=Phase::Closed;row.live_generation=None;row.blocked=false;
        dormant_receipt(row).ok_or("enrollment receipt absent".into())
    });
    if result.is_err(){
        if let Some(row)=s.session_routes.reserved.rows.get_mut(&id){row.blocked=true;}
    }else if let Ok(mut runtime)=svc.enrollment_control.transient.lock(){runtime.owners.remove(&id);runtime.pending.remove(&id);runtime.lanes.remove(&id);}
    // Deliberate local-only retirement, even when previous queue outcome was
    // uncertain. Do not send a withdrawal from a restored transport context.
    Ok(Reply::DormantRetirement(result?))
}

pub(in crate::service) async fn receive(svc:&CenteralService,peer:[u8;32],wire:Wire){
    let p=wire.proposal();
    if !proposal_valid(p){return;}
    let mut s=svc.state.lock().await;
    let Some(target)=incoming_route(svc,&s,peer)else{return;};
    let local=s.current_device_id.as_str();
    let remote=hex::encode(peer);
    match wire{
        Wire::Offer{proposal}=>{
            if proposal.initiator_device!=remote||proposal.responder_device!=local{return;}
            let Some(owner)=owner_stamp(svc,&s,&proposal.app_id)else{return;};
            if s.session_routes.reserved.rows.contains_key(&proposal.id)
                ||s.session_routes.reserved.rows.values().any(|row|row.direction==Direction::Incoming
                    &&row.control.as_ref().is_some_and(|b|b.proposal.app_id==proposal.app_id&&b.proposal.initiator_device==remote&&b.proposal.operation==proposal.operation))
            {return;}
            // Remote metadata can only propose a volatile review. A verified
            // local responder must explicitly bind its original grant later.
            let Ok(mut runtime)=svc.enrollment_control.transient.lock()else{return;};
            retain_pending_lifetime(svc,&s,&mut runtime);
            if runtime.pending.len()>=MAX_RESERVED_ROWS||runtime.pending.contains_key(&proposal.id)
                ||runtime.pending.values().any(|p|p.proposal.app_id==proposal.app_id&&p.proposal.initiator_device==remote&&p.proposal.operation==proposal.operation){return;}
            runtime.pending.insert(proposal.id.clone(),Pending{proposal,generation:target.generation,owner,withdrawn:false});
        }
        Wire::Accepted{proposal,responder_review}=>{
            if proposal.responder_device!=remote||proposal.initiator_device!=local||!valid_pairing_generation(&responder_review){return;}
            let Some(row)=s.session_routes.reserved.rows.get(&proposal.id)else{return;};
            if row.direction!=Direction::Outgoing||row.phase!=Phase::Requested||row.control.as_ref().is_none_or(|b|b.proposal!=proposal){return;}
            let Some(caller)=original_caller(svc,&proposal.id,row)else{return;};
            let Some(a)=row_admission(&caller,&s,row,Role::Initiator)else{return;};
            let Ok(guard)=current_admission(&caller,&s,&proposal.app_id,&a)else{return;};
            if !row_current(&caller,row,&a,guard.revision()){return;}
            let _=transaction(&caller,&mut s,guard,&proposal.id,|store|{
                let row=store.rows.get_mut(&proposal.id).ok_or("enrollment absent")?;
                row.control.as_mut().ok_or("enrollment control absent")?.peer_review=Some(responder_review);
                row.phase=Phase::Open;Ok(())
            });
        }
        Wire::Retired{proposal}=>{
            let incoming=proposal.initiator_device==remote&&proposal.responder_device==local;
            let outgoing=proposal.responder_device==remote&&proposal.initiator_device==local;
            if !incoming&&!outgoing{return;}
            let id=proposal.id.clone();
            if incoming{
                // A remote withdrawal is not local authorization, but exact
                // negative metadata must survive same-generation replay.
                // Bound it in the same pending map; clear on actual generation
                // disconnect or changed local owner lifetime, never on list.
                if let Some(owner)=owner_stamp(svc,&s,&proposal.app_id){
                    if let Ok(mut runtime)=svc.enrollment_control.transient.lock(){
                        retain_pending_lifetime(svc,&s,&mut runtime);
                        if let Some(p)=runtime.pending.get_mut(&id){
                            if p.proposal==proposal&&p.generation==target.generation&&p.owner==owner{p.withdrawn=true;}
                        }
                        // An unheard Retired has no previously admitted
                        // review to withdraw; do not manufacture a record.
                    }
                }
            }
            let Some(row)=s.session_routes.reserved.rows.get(&id)else{return;};
            if row.phase==Phase::Closed||row.live_generation!=Some(target.generation)
                ||row.peer_device!=remote||row.owner.account!=target.account
                ||row.direction!=if incoming{Direction::Incoming}else{Direction::Outgoing}
                ||row.control.as_ref().is_none_or(|b|b.proposal!=proposal){return;}
            // An authenticated original peer may retire only the exact row;
            // withdrawal is not a grant and requires no current local grant.
            let result=transaction(svc,&mut s,(),&id,|store|{
                let row=store.rows.get_mut(&id).ok_or("enrollment absent")?;
                row.phase=Phase::Closed;row.live_generation=None;row.blocked=false;Ok(())
            });
            if result.is_err(){if let Some(row)=s.session_routes.reserved.rows.get_mut(&id){row.blocked=true;}}
            else if let Ok(mut runtime)=svc.enrollment_control.transient.lock(){runtime.owners.remove(&id);runtime.lanes.remove(&id);}
        }
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;
    #[test]
    fn enrollment_dormant_recovery_rejects_retained_generation_mismatch(){
        assert!(recovery_generation_matches(Some(7),7));
        assert!(!recovery_generation_matches(Some(7),8));
        assert!(recovery_generation_matches(None,7));
        assert!(!recovery_generation_matches(None,0));
    }
    #[tokio::test(flavor="current_thread")]
    async fn enrollment_send_deadline_distinguishes_enqueue_uncertainty(){
        let committed=std::sync::atomic::AtomicBool::new(false);
        let before=bounded_send(&committed,std::time::Duration::from_millis(1),std::future::pending::<Result<(),String>>()).await;
        assert_eq!(before.unwrap_err(),SEND_NOT_ENQUEUED);
        // Synthetic observation of the actual nonawaiting enqueue boundary.
        // No assertion that a remote frame was written or canceled.
        let after=bounded_send(&committed,std::time::Duration::from_millis(1),async{
            committed.store(true,std::sync::atomic::Ordering::Release);
            std::future::pending::<Result<(),String>>().await
        }).await;
        assert_eq!(after.unwrap_err(),SEND_UNCERTAIN);
    }

    #[test]
    fn enrollment_control_capability_is_disabled_by_default_and_exact_generation(){
        let runtime=Runtime::default();let peer=[91u8;32];
        runtime.hello(peer,7,true);
        assert!(!runtime.capability.supports(&peer,7));
        runtime.enable_private_fixture();
        runtime.hello(peer,7,false);
        assert!(!runtime.capability.supports(&peer,7)); // old peer omitted flag
        runtime.hello(peer,7,true);
        assert!(runtime.capability.supports(&peer,7));
        assert!(!runtime.capability.supports(&peer,8));
        runtime.hello(peer,8,false);
        runtime.hello(peer,7,true); // stale old-generation observation
        assert!(!runtime.capability.supports(&peer,7));
        assert!(!runtime.capability.supports(&peer,8));
        runtime.hello(peer,8,true);
        runtime.disconnect(&peer,7);
        assert!(runtime.capability.supports(&peer,8));
        runtime.disconnect(&peer,8);
        assert!(!runtime.capability.supports(&peer,8));
    }
}
