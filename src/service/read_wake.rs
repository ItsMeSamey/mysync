//! One selected authenticated same-account READ readiness observation. No grant.
use super::*;
use super::folder_read::ApprovedExport;
use centeral_sdk::{read_wake as wire,app_unregister::AppRegistrationBinding,live_folder};
use std::{sync::Mutex as Lock,time::{Instant,Duration}};
use wire::{State as S,Reason as Why,Outcome};
type R<T>=std::result::Result<T,String>;
const LIMIT:usize=32;
const AGE:Duration=Duration::from_secs(12);
fn changed()->String{"Original reviewed read wake unavailable".into()}
fn o(state:S,reason:Why)->Outcome{Outcome::new(state,reason)}
#[derive(Clone,PartialEq,Eq)]
struct Route{peer:[u8;32],generation:u64,account:String,local:String,instance:String,pairing:String,added_at:u64}
impl Route {
    fn capture(service:&CenteralService,state:&ServiceState,peer:[u8;32])->R<Self>{
        let route=service.own_device_route(state,peer).ok_or_else(changed)?;
        let id=hex::encode(peer);
        let mut records=state.devices.iter().filter(|d|d.id==id&&!d.current&&!d.revoked);
        let device=records.next().ok_or_else(changed)?;
        if records.next().is_some()||route.account!=state.local_public_key{return Err(changed())}
        Ok(Self{peer,generation:route.generation,account:route.account,local:state.current_device_id.clone(),
            instance:service.persistent_forward_instance.clone(),pairing:state.pairing_owner_generation.clone(),added_at:device.added_at})
    }
    fn current(&self,s:&CenteralService,state:&ServiceState)->bool{Self::capture(s,state,self.peer).is_ok_and(|r|r==*self)}
    fn event(&self,s:&CenteralService)->bool{s.peer_event_generation==Some((self.peer,self.generation))}
}
fn binding(s:&CenteralService,state:&ServiceState)->R<AppRegistrationBinding>{
    let b=s.app_registration_binding(state,wire::APP).map_err(|_|changed())?.ok_or_else(changed)?;
    if b.account_public_key!=state.local_public_key||!CenteralService::app_accepts_protocol(state,wire::APP,live_folder::PROTOCOL){return Err(changed())}
    Ok(b)
}
struct Out{route:Route,registration:AppRegistrationBinding,query:wire::Query,identity:Arc<()>,reply:tokio::sync::oneshot::Sender<Outcome>}
struct In{route:Route,query:wire::Query,until:Instant,claimed:bool}
#[derive(Default)]
struct Inner{stopped:bool,host:Option<Arc<()>>,capabilities:BTreeMap<[u8;32],(Route,bool)>,
    outgoing:BTreeMap<String,Out>,incoming:BTreeMap<String,In>,seen:BTreeMap<([u8;32],u64,String),Instant>}
#[derive(Default)]
pub(super) struct Runtime{inner:Lock<Inner>,notify:Notify}
pub(super) struct HostToken{owner:Arc<Runtime>,identity:Arc<()>}
impl Drop for HostToken{fn drop(&mut self){
    if let Ok(mut i)=self.owner.inner.lock(){if i.host.as_ref().is_some_and(|h|Arc::ptr_eq(h,&self.identity)){i.host=None;i.incoming.clear();}}
    self.owner.notify.notify_waiters();
}}
struct Pending{owner:Arc<Runtime>,id:String,identity:Arc<()>}
impl Drop for Pending{fn drop(&mut self){
    if let Ok(mut i)=self.owner.inner.lock(){if i.outgoing.get(&self.id).is_some_and(|p|Arc::ptr_eq(&p.identity,&self.identity)){i.outgoing.remove(&self.id);}}
}}
impl Runtime{
    fn prune(i:&mut Inner){let now=Instant::now();i.incoming.retain(|_,p|p.until>now);i.seen.retain(|_,end|*end>now);}
    fn current_host(i:&Inner,h:&HostToken)->bool{!i.stopped&&i.host.as_ref().is_some_and(|v|Arc::ptr_eq(v,&h.identity))}
    pub(super) fn hello(&self,s:&CenteralService,state:&ServiceState,peer:[u8;32],capable:bool){
        if let Ok(mut i)=self.inner.lock(){if i.stopped{return}i.capabilities.remove(&peer);
            if let Ok(r)=Route::capture(s,state,peer){if r.event(s){i.capabilities.insert(peer,(r,capable));}}}
    }
    pub(super) fn stop(&self){if let Ok(mut i)=self.inner.lock(){i.stopped=true;i.host=None;i.incoming.clear();i.outgoing.clear();i.seen.clear();i.capabilities.clear();}self.notify.notify_waiters();}
    pub(super) fn attach(self:&Arc<Self>)->R<HostToken>{
        let mut i=self.inner.lock().map_err(|_|changed())?;
        if i.stopped||i.host.is_some(){return Err(changed())}
        let identity=Arc::new(());i.host=Some(identity.clone());drop(i);
        self.notify.notify_waiters();Ok(HostToken{owner:self.clone(),identity})
    }
    pub(super) fn receive_query(&self,s:&CenteralService,state:&ServiceState,peer:[u8;32],q:wire::Query){
        if !q.valid(){return}
        let Ok(route)=Route::capture(s,state,peer)else{return};
        if !route.event(s)||q.account!=route.account||q.requester_device!=hex::encode(peer)||q.host_device!=route.local{return}
        let Ok(mut i)=self.inner.lock()else{return};Self::prune(&mut i);
        if i.stopped||i.incoming.len()>=LIMIT||i.seen.len()>=256||!i.capabilities.get(&peer).is_some_and(|(r,c)|*c&&*r==route){return}
        let key=(peer,route.generation,q.request_id.clone());
        if i.seen.contains_key(&key)||i.incoming.contains_key(&q.request_id){return}
        i.seen.insert(key,Instant::now()+AGE+AGE);
        i.incoming.insert(q.request_id.clone(),In{route,query:q,until:Instant::now()+AGE,claimed:false});
        drop(i);self.notify.notify_one();
    }
    pub(super) async fn next(&self,s:&CenteralService,host:&HostToken)->R<Option<wire::Query>>{
        let deadline=tokio::time::Instant::now()+Duration::from_secs(5);
        loop{
            let notified=self.notify.notified();tokio::pin!(notified);notified.as_mut().enable();
            {let state=s.state.lock().await;let mut i=self.inner.lock().map_err(|_|changed())?;
                if !Self::current_host(&i,host){return Err(changed())}
                Self::prune(&mut i);i.incoming.retain(|_,p|p.route.current(s,&state));
                if let Some(p)=i.incoming.values_mut().find(|p|!p.claimed){p.claimed=true;return Ok(Some(p.query.clone()))}}
            if tokio::time::timeout_at(deadline,notified).await.is_err(){return Ok(None)}
        }
    }
    pub(super) async fn complete(&self,s:&CenteralService,h:&HostToken,id:&str,hint:Outcome,root:Option<ApprovedExport>)->R<()>{
        if !hint.peer_valid()||(hint.state==S::Ready)!=root.is_some(){return Err(changed())}
        let (query,route,outcome)={let state=s.state.lock().await;let i=self.inner.lock().map_err(|_|changed())?;
            if !Self::current_host(&i,h){return Err(changed())}
            let p=i.incoming.get(id).filter(|p|p.claimed&&p.until>Instant::now()&&p.route.current(s,&state)).ok_or_else(changed)?;
            let actual=if hint.state==S::Ready&&!root.as_ref().is_some_and(|r|s.read_wake_ready(&state,r)){o(S::Unavailable,Why::RootUnavailable)}else{hint};
            (p.query.clone(),p.route.clone(),actual)};
        let frame=PeerFrame::ReviewedReadWakeReplyV1{reply:wire::Reply{query,outcome}};
        let (bytes,_permit)=s.serialize_peer_value(&frame,"Read wake response too large").await?;
        let reservation=s.network.as_ref().ok_or_else(changed)?.reserve_shared(route.peer,Some(route.generation),bytes).await.map_err(|_|changed())?;
        let pending={let state=s.state.lock().await;let mut i=self.inner.lock().map_err(|_|changed())?;
            if !Self::current_host(&i,h)||!route.current(s,&state)||!i.incoming.get(id).is_some_and(|p|p.claimed&&p.route==route&&p.until>Instant::now())||
                (outcome.state==S::Ready&&!root.as_ref().is_some_and(|r|s.read_wake_ready(&state,r))){return Err(changed())}
            i.incoming.remove(id);reservation.commit().map_err(|_|changed())?};
        pending.wait().await.map_err(|_|changed())
    }
    pub(super) fn receive_reply(&self,s:&CenteralService,state:&ServiceState,peer:[u8;32],reply:wire::Reply){
        if !reply.valid(){return}
        let Ok(mut i)=self.inner.lock()else{return};let id=&reply.query.request_id;
        if i.outgoing.get(id).is_some_and(|p|p.route.peer==peer&&p.route.event(s)&&p.route.current(s,state)&&p.query==reply.query&&
            binding(s,state).is_ok_and(|b|b==p.registration)){
            if let Some(p)=i.outgoing.remove(id){let _=p.reply.send(reply.outcome);}
        }
    }
    pub(super) async fn query_admitted(self:&Arc<Self>,s:&CenteralService,req:wire::Request,mut admit:impl FnMut(&ServiceState)->R<()>)->wire::Receipt{
        let receipt=|outcome|wire::Receipt{request_id:req.request_id.clone(),device_id:req.device_id.clone(),outcome};
        let unavailable=|reason|receipt(o(S::Unavailable,reason));
        let unknown=||receipt(o(S::Unknown,Why::OriginalUnobserved));
        if !req.valid(){return unavailable(Why::RouteUnavailable)}
        let Ok(peer)=decode_public_key(&req.device_id)else{return unavailable(Why::RouteUnavailable)};
        let (query,route,registration,receiver,_owner)={let state=s.state.lock().await;
            if admit(&state).is_err(){return unavailable(Why::OwnerChanged)}
            let Ok(route)=Route::capture(s,&state,peer)else{return unavailable(Why::RouteUnavailable)};
            let Ok(registration)=binding(s,&state)else{return unavailable(Why::RegistrationChanged)};
            let Ok(mut i)=self.inner.lock()else{return unknown()};Self::prune(&mut i);
            if i.stopped{return unavailable(Why::OwnerChanged)}
            let Some((_,capable))=i.capabilities.get(&peer).filter(|(r,_)|*r==route)else{return unknown()};
            if !capable{return receipt(o(S::Unsupported,Why::PeerUnsupported))}
            let key=(peer,route.generation,req.request_id.clone());
            if i.outgoing.contains_key(&req.request_id)||i.seen.contains_key(&key){return receipt(o(S::Unknown,Why::DuplicateOriginal))}
            if i.outgoing.len()>=LIMIT||i.outgoing.values().any(|p|p.route.peer==peer)||i.seen.len()>=256{return unavailable(Why::Busy)}
            let q=wire::Query{request_id:req.request_id.clone(),account:route.account.clone(),requester_device:route.local.clone(),host_device:req.device_id.clone()};
            let (reply,receiver)=tokio::sync::oneshot::channel();let identity=Arc::new(());
            i.seen.insert(key,Instant::now()+AGE+AGE);
            i.outgoing.insert(req.request_id.clone(),Out{route:route.clone(),registration:registration.clone(),query:q.clone(),identity:identity.clone(),reply});
            (q,route,registration,receiver,Pending{owner:self.clone(),id:req.request_id.clone(),identity})};
        let frame=PeerFrame::ReviewedReadWakeQueryV1{query};
        let Ok((bytes,_permit))=s.serialize_peer_value(&frame,"Read wake request too large").await else{return unknown()};
        let Some(network)=s.network.as_ref()else{return unavailable(Why::RouteUnavailable)};
        let deadline=tokio::time::Instant::now()+AGE;
        let Ok(Ok(reservation))=tokio::time::timeout_at(deadline,network.reserve_shared(peer,Some(route.generation),bytes)).await else{return unknown()};
        let pending={let state=s.state.lock().await;let Ok(i)=self.inner.lock()else{return unknown()};
            if i.stopped||admit(&state).is_err()||!route.current(s,&state)||!binding(s,&state).is_ok_and(|b|b==registration)||
                !i.outgoing.get(&req.request_id).is_some_and(|p|Arc::ptr_eq(&p.identity,&_owner.identity)){return unknown()}
            let Ok(p)=reservation.commit()else{return unknown()};p};
        if !matches!(tokio::time::timeout_at(deadline,pending.wait()).await,Ok(Ok(()))){return unknown()}
        let Ok(Ok(result))=tokio::time::timeout_at(deadline,receiver).await else{return unknown()};
        let state=s.state.lock().await;
        if admit(&state).is_err()||!route.current(s,&state)||!binding(s,&state).is_ok_and(|b|b==registration){return unknown()}
        receipt(result)
    }
}
