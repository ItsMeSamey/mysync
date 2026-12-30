// SPDX-License-Identifier: MIT
//! Original authenticated broad-folder ingress -> one Android local host
//! demand, scoped to the live Provider. No additional peer message, polling,
//! filesystem grant or durable token.
use super::{super::*, provider::Pinned, Owner, APP, OP_LIMIT, R};
use std::{sync::{Arc, Mutex}, time::Instant};

const PENDING_MAX:usize=16;

#[derive(Clone)]
struct Pending {
    owner:Owner,
    pinned:Pinned,
    session:SessionRecord,
    device:String,
    generation:u64,
    deadline:Instant,
    observer:Option<String>,
}
impl Pending {
    fn capture(service:&CenteralService,state:&ServiceState,peer:[u8;32],session:&SessionRecord,at:Instant)->R<Self>{
        if session.status!=SessionStatus::Requested || session.owner_app!=APP{
            return Err("Original incoming folder request unavailable".into());
        }
        let Some((event_peer,generation))=service.peer_event_generation else {
            return Err("Original incoming folder transport unavailable".into());
        };
        if event_peer!=peer{return Err("Original incoming folder peer changed".into());}
        let owner=Owner{account:state.local_public_key.clone(),local:state.current_device_id.clone()};
        owner.verify()?;
        let pinned=Pinned::existing(service,state,owner.clone())?;
        let device=hex::encode(peer);
        let pending=Self{owner,pinned,session:session.clone(),device,generation,deadline:at+OP_LIMIT,observer:None};
        if !pending.current(service,state,at){return Err("Original incoming folder route changed".into());}
        Ok(pending)
    }
    fn current(&self,service:&CenteralService,state:&ServiceState,at:Instant)->bool{
        if at>=self.deadline{return false;}
        let mut rows=state.sessions.iter().filter(|row|row.id==self.session.id);
        rows.next()==Some(&self.session)&&rows.next().is_none()&&
            self.pinned.route(service,state,&self.session,&self.device,false,self.generation).is_ok()
    }
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub(in crate::service) struct DemandIdentity {
    pub(in crate::service) token:String,
    pub(in crate::service) account:String,
    pub(in crate::service) local:String,
    pub(in crate::service) epoch:String,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub(in crate::service) enum DemandEvent {
    Start{identity:DemandIdentity,remaining_millis:u64},
    Retire{identity:DemandIdentity},
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(in crate::service) enum DemandResult{Claimed,NoGrants,Refused,Unknown,Retired}

#[derive(Clone,PartialEq,Eq)]
struct Observer{owner:Owner,epoch:String,token:String}
struct Demand {
    identity:DemandIdentity,
    owner:Owner,
    observer:String,
    pinned:Pinned,
    claim:Option<Arc<()>>,
    claimed:bool,
    acknowledged:bool,
    stopping:bool,
    retirement_sent:bool,
    terminal_seen:bool,
}
impl Demand {
    fn matches(&self,owner:&Owner,epoch:&str,observer:&str,token:&str)->bool{
        self.owner==*owner&&self.identity.epoch==epoch&&self.observer==observer&&self.identity.token==token
    }
    fn current(&self,service:&CenteralService,state:&ServiceState)->bool{
        !self.stopping&&self.pinned.verify(service,state).is_ok()
    }
}
#[derive(Default)]
struct Inner {
    stopped:bool,
    observer:Option<Observer>,
    pending:BTreeMap<String,Pending>,
    active:Option<Demand>,
}
#[derive(Default)]
pub(in crate::service) struct HostDemandRegistry {
    inner:Mutex<Inner>,
    notify:Notify,
}
impl HostDemandRegistry {
    fn lock(&self)->R<std::sync::MutexGuard<'_,Inner>>{
        self.inner.lock().map_err(|_|"Original folder demand unavailable".into())
    }
    fn prune(inner:&mut Inner,service:&CenteralService,state:&ServiceState,at:Instant)->bool{
        let before=(inner.pending.len(),inner.active.as_ref().map(|a|a.stopping));
        inner.pending.retain(|_,p|p.current(service,state,at));
        if let Some(active)=inner.active.as_mut(){
            if !active.current(service,state)||(!active.claimed&&!inner.pending.values().any(|p|p.owner==active.owner&&p.observer.as_deref()==Some(active.observer.as_str()))){
                active.stopping=true;
            }
        }
        if inner.active.as_ref().is_some_and(|a|a.terminal_seen&&a.claim.is_none()){
            inner.active=None;
        }
        before!=(inner.pending.len(),inner.active.as_ref().map(|a|a.stopping))
    }
    fn observer_matches(inner:&Inner,owner:&Owner,epoch:&str,observer:&str)->bool{
        inner.observer.as_ref().is_some_and(|o|o.owner==*owner&&o.epoch==epoch&&o.token==observer)
    }
    fn retire_locked(inner:&mut Inner,old:&Observer){
        inner.pending.retain(|_,p|p.observer.as_deref()!=Some(old.token.as_str()));
        if let Some(active)=inner.active.as_mut().filter(|a|a.observer==old.token&&a.identity.epoch==old.epoch){
            active.stopping=true;active.terminal_seen=true;
            if active.claim.is_none(){inner.active=None;}
        }
    }
    /// Actual original verified FGS subscriber, independent from the
    /// native account epoch (FGS may restart inside the same Provider).
    pub(in crate::service) fn attach_observer(&self,owner:&Owner,epoch:&str,observer:&str)->bool{
        if owner.verify().is_err()||!hex64(epoch)||!hex32(observer){return false;}
        let Ok(mut inner)=self.lock() else{return false};
        if inner.stopped{return false;}
        if let Some(old)=inner.observer.as_ref(){
            if old.token==observer{return false;} // one exact waiter, not duplicate attach
        }
        if let Some(old)=inner.observer.take(){Self::retire_locked(&mut inner,&old);}
        for p in inner.pending.values_mut().filter(|p|p.owner==*owner&&p.observer.is_none()){
            p.observer=Some(observer.to_owned());
        }
        inner.observer=Some(Observer{owner:owner.clone(),epoch:epoch.to_owned(),token:observer.to_owned()});
        drop(inner);self.notify.notify_waiters();true
    }
    pub(in crate::service) fn retire_observer(&self,epoch:&str,observer:&str)->bool{
        let Ok(mut inner)=self.lock() else{return false};
        let Some(old)=inner.observer.as_ref().filter(|o|o.epoch==epoch&&o.token==observer).cloned() else{return false};
        inner.observer=None;Self::retire_locked(&mut inner,&old);
        drop(inner);self.notify.notify_waiters();true
    }
    /// Called under original service state lock, and only after the actual
    /// newly inserted authenticated event + exact route were persisted.
    pub(in crate::service) fn observe_requested(&self,service:&CenteralService,state:&ServiceState,peer:[u8;32],
        session:&SessionRecord,at:Instant){
        let Ok(mut pending)=Pending::capture(service,state,peer,session,at) else{return};
        let Ok(mut inner)=self.lock() else{return};
        if inner.stopped{return;}
        Self::prune(&mut inner,service,state,at);
        if inner.pending.len()>=PENDING_MAX||inner.pending.contains_key(&session.id){return;}
        pending.observer=inner.observer.as_ref().filter(|o|o.owner==pending.owner).map(|o|o.token.clone());
        inner.pending.insert(session.id.clone(),pending);
        drop(inner);
        self.notify.notify_waiters();
    }
    /// Consume original captured request, not a replayed event journal row.
    /// The event queue may have evicted the request while the app cold starts.
    /// No prior-Provider persisted row or newly resolved peer can substitute.
    pub(in crate::service) fn take_next(&self,service:&CenteralService,state:&ServiceState,owner:&Owner,
        at:Instant)->Option<(SessionRecord,Instant,u64)>{
        let mut inner=self.lock().ok()?;
        if inner.stopped{return None;}
        Self::prune(&mut inner,service,state,at);
        let active=inner.active.as_ref().filter(|a|a.owner==*owner&&a.claimed&&a.current(service,state))?;
        let id=inner.pending.values().filter(|p|p.owner==*owner&&p.observer.as_deref()==Some(active.observer.as_str()))
            .min_by_key(|p|p.deadline)?.session.id.clone();
        let pending=inner.pending.remove(&id)?;
        Some((pending.session,pending.deadline,pending.generation))
    }
    /// One trusted FGS subscriber calls this from its original native
    /// MobileRequest owner. Outer native shutdown cancels this wait. The
    /// registry independently excludes foreign account/registration/peer.
    pub(in crate::service) async fn next(&self,service:&CenteralService,owner:&Owner,epoch:&str,observer:&str)->R<Option<DemandEvent>>{
        owner.verify()?;
        if !hex64(epoch)||!hex32(observer){return Err("Original folder demand epoch invalid".into());}
        loop{
            let wake=self.notify.notified();
            let global=service.event_notify.notified();
            tokio::pin!(wake,global);
            wake.as_mut().enable();global.as_mut().enable();
            let deadline={
                let state=service.state.lock().await;
                let mut inner=self.lock()?;
                if inner.stopped||service.controlled.is_stopping()||!Self::observer_matches(&inner,owner,epoch,observer){return Ok(None);}
                Self::prune(&mut inner,service,&state,Instant::now());
                if let Some(active)=inner.active.as_mut(){
                    if active.owner==*owner&&active.identity.epoch==epoch&&active.observer==observer&&
                        active.stopping&&!active.terminal_seen&&!active.retirement_sent{
                        active.retirement_sent=true;
                        return Ok(Some(DemandEvent::Retire{identity:active.identity.clone()}));
                    }
                }else if !service.desktop_folder_hosts.has_host(){
                    if let Some(pending)=inner.pending.values().filter(|p|p.owner==*owner&&p.observer.as_deref()==Some(observer)).min_by_key(|p|p.deadline){
                        let remaining=pending.deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
                        if remaining>0{
                            let identity=DemandIdentity{token:hex::encode(rand::random::<[u8;16]>()),
                                account:owner.account.clone(),local:owner.local.clone(),epoch:epoch.to_owned()};
                            inner.active=Some(Demand{identity:identity.clone(),owner:owner.clone(),observer:observer.to_owned(),pinned:pending.pinned.clone(),
                                claim:None,claimed:false,acknowledged:false,stopping:false,retirement_sent:false,terminal_seen:false});
                            return Ok(Some(DemandEvent::Start{identity,remaining_millis:remaining}));
                        }
                    }
                }
                inner.pending.values().map(|p|p.deadline).min()
            };
            let expiry=async{
                if let Some(deadline)=deadline{tokio::time::sleep_until(deadline.into()).await}
                else{std::future::pending::<()>().await}
            };
            tokio::select!{_=wake=>{},_=global=>{},_=expiry=>{}}
        }
    }
    pub(in crate::service) fn current(&self,service:&CenteralService,state:&ServiceState,owner:&Owner,epoch:&str,observer:&str,token:&str,at:Instant)->bool{
        let Ok(mut inner)=self.lock() else{return false};
        if inner.stopped||!Self::observer_matches(&inner,owner,epoch,observer){return false;}
        let changed=Self::prune(&mut inner,service,state,at);
        let current=inner.active.as_ref().is_some_and(|a|a.matches(owner,epoch,observer,token)&&a.current(service,state));
        drop(inner);if changed{self.notify.notify_waiters();}current
    }
    /// Reserve exact current issued token before the real native HostRegistry
    /// claim. A manual/other token cannot satisfy this original demand.
    pub(in crate::service) fn reserve_claim(&self,service:&CenteralService,state:&ServiceState,owner:&Owner,epoch:&str,
        token:&str,claim:&Arc<()>,at:Instant)->R<Instant>{
        let mut inner=self.lock()?;
        if inner.stopped{return Err("Original folder demand retired".into());}
        Self::prune(&mut inner,service,state,at);
        let observer=inner.observer.as_ref().filter(|o|o.owner==*owner&&o.epoch==epoch)
            .ok_or("Original folder demand observer unavailable")?.token.clone();
        let deadline=inner.pending.values().filter(|p|p.owner==*owner&&p.observer.as_deref()==Some(observer.as_str())).map(|p|p.deadline).min()
            .ok_or("Original folder demand expired")?;
        let active=inner.active.as_mut().filter(|a|a.matches(owner,epoch,&observer,token)&&a.current(service,state)&&a.claim.is_none())
            .ok_or("Original folder host demand unavailable")?;
        active.claim=Some(claim.clone());
        Ok(deadline)
    }
    pub(in crate::service) fn reserved_current(&self,service:&CenteralService,state:&ServiceState,
        owner:&Owner,epoch:&str,token:&str,claim:&Arc<()>,at:Instant)->bool{
        let Ok(mut inner)=self.lock() else{return false};
        if inner.stopped{return false;}
        Self::prune(&mut inner,service,state,at);
        inner.active.as_ref().is_some_and(|a|a.owner==*owner&&a.identity.epoch==epoch&&a.identity.token==token&&
            Self::observer_matches(&inner,owner,epoch,&a.observer)&&a.current(service,state)&&
            a.claim.as_ref().is_some_and(|c|Arc::ptr_eq(c,claim)))
    }
    /// Called only after existing real mode9 claim succeeded and its actual
    /// Claimed frame was written to the original retained descriptor.
    pub(in crate::service) fn host_claimed(&self,service:&CenteralService,state:&ServiceState,claim:&Arc<()>,at:Instant)->R<()>{
        let mut inner=self.lock()?;
        Self::prune(&mut inner,service,state,at);
        if inner.stopped{return Err("Original folder demand retired".into());}
        let current=inner.active.as_mut().filter(|a|a.current(service,state)&&a.claim.as_ref().is_some_and(|c|Arc::ptr_eq(c,claim)))
            .ok_or("Original folder host claim changed")?;
        current.claimed=true;
        drop(inner);self.notify.notify_waiters();
        Ok(())
    }
    /// Only the original native Claim's RAII retirement may clear its slot.
    pub(in crate::service) fn host_retired(&self,claim:&Arc<()>){
        if let Ok(mut inner)=self.lock(){
            if let Some(active)=inner.active.as_mut().filter(|a|a.claim.as_ref().is_some_and(|c|Arc::ptr_eq(c,claim))){
                active.claim=None;active.claimed=false;active.stopping=true;
                let observer=active.observer.clone();
                inner.pending.retain(|_,p|p.observer.as_deref()!=Some(observer.as_str()));
                if inner.active.as_ref().is_some_and(|a|a.terminal_seen){inner.active=None;}
            }
        }
        self.notify.notify_waiters();
    }
    /// Framework receipt is advisory for Claimed: require the actual native
    /// claim identity and original valid token. A real frame may have reached
    /// Kotlin just before the native writer marked it; wait on that one
    /// marker/retirement (never poll or extend its original deadline).
    pub(in crate::service) async fn finish(&self,service:&CenteralService,owner:&Owner,epoch:&str,observer:&str,
        token:&str,result:DemandResult)->bool{
        loop{
            let wake=self.notify.notified();tokio::pin!(wake);wake.as_mut().enable();
            let wait={
                let state=service.state.lock().await;
                let Ok(mut inner)=self.lock() else{return false};
                if inner.stopped||!Self::observer_matches(&inner,owner,epoch,observer){return false;}
                Self::prune(&mut inner,service,&state,Instant::now());
                let deadline=inner.pending.values().filter(|p|p.owner==*owner&&p.observer.as_deref()==Some(observer)).map(|p|p.deadline).min();
                let Some(active)=inner.active.as_mut().filter(|a|a.matches(owner,epoch,observer,token)) else{return false};
                if result==DemandResult::Claimed{
                    if !active.current(service,&state)||active.claim.is_none()||active.acknowledged||
                        !service.desktop_folder_hosts.has_host(){return false;}
                    if active.claimed{active.acknowledged=true;return true;}
                    let Some(deadline)=deadline else{return false;};
                    deadline
                }else{
                    active.stopping=true;active.terminal_seen=true;
                    let has_claim=active.claim.is_some();
                    inner.pending.retain(|_,p|p.observer.as_deref()!=Some(observer));
                    if !has_claim{inner.active=None;}
                    drop(inner);self.notify.notify_waiters();return true;
                }
            };
            if tokio::time::timeout_at(wait.into(),wake).await.is_err(){return false;}
        }
    }
    /// Original Provider shutdown only, not a successor in the same account.
    pub(in crate::service) fn stop(&self){
        if let Ok(mut inner)=self.lock(){inner.stopped=true;inner.observer=None;inner.pending.clear();inner.active=None;}
        self.notify.notify_waiters();
    }
}
fn hex32(value:&str)->bool{value.len()==32&&value.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))}
fn hex64(value:&str)->bool{value.len()==64&&value.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn exact_observer_replacement_cannot_retire_successor(){
        let registry=HostDemandRegistry::default();
        let owner=Owner{account:"a".repeat(64),local:"b".repeat(64)};
        let epoch="c".repeat(64);let first="d".repeat(32);let next="e".repeat(32);
        assert!(registry.attach_observer(&owner,&epoch,&first));
        assert!(!registry.attach_observer(&owner,&epoch,&first));
        assert!(registry.attach_observer(&owner,&epoch,&next));
        assert!(!registry.retire_observer(&epoch,&first));
        assert!(registry.lock().unwrap().observer.as_ref().is_some_and(|o|o.token==next));
        assert!(registry.retire_observer(&epoch,&next));
        assert!(registry.lock().unwrap().observer.is_none());
        registry.stop();assert!(!registry.attach_observer(&owner,&epoch,&first));
    }
    #[test]
    fn original_epoch_shape_only(){
        assert!(hex64(&"a".repeat(64)));
        assert!(!hex64(&"A".repeat(64)));
        assert!(!hex64(&"a".repeat(32)));
    }
}

#[cfg(all(test,target_os="linux",feature="mesh-core"))]
mod actual_ingress_tests{
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use crate::service::desktop_folder_rw::{actual_tests::Lease,wire};
    use serde_json::json;
    use std::time::Duration;

    async fn revision(service:&CenteralService)->R<String>{
        let state=service.state.lock().await;
        service.app_registration_binding(&state,APP).map_err(|_|"Original registration unavailable")?
            .map(|b|b.registration_revision).ok_or("Original registration absent".into())
    }
    async fn exercise(pair:&mut OwnedMeshPair)->R<()>{
        pair.setup_runtime_pair().await?;
        let left=pair.pair().side(0)?;let right=pair.pair().side(1)?;
        let lo=Owner{account:left.account_id.clone(),local:left.device_id.clone()};
        let ro=Owner{account:right.account_id.clone(),local:right.device_id.clone()};
        let ls=pair.service(0)?;let rs=pair.service(1)?;
        let mut ll=Lease{live:true};let mut rl=Lease{live:true};
        Pinned::capture(&ls,lo.clone(),&mut ll).await?;
        Pinned::capture(&rs,ro.clone(),&mut rl).await?;
        tokio::join!(ls.broadcast_current_account_state(),rs.broadcast_current_account_state());
        tokio::time::timeout(Duration::from_secs(12),async{
            loop{
                if revision(&ls).await.ok()==revision(&rs).await.ok()&&revision(&ls).await.is_ok(){break;}
                tokio::time::sleep(Duration::from_millis(10)).await; // qualification fixture only
            }
        }).await.map_err(|_|"Actual registration convergence unobserved")?;
        let opener=Pinned::capture(&ls,lo,&mut ll).await?;
        let hosts=rs.desktop_folder_hosts.clone();
        let demand=&hosts.mobile_demand;
        let epoch="c".repeat(64);
        let observer="b".repeat(32);
        assert!(demand.attach_observer(&ro,&epoch,&observer));
        let (session,peer)=opener.open(&ls,&right.device_id,Instant::now()+OP_LIMIT,&mut ll).await?;
        let Some(DemandEvent::Start{identity,remaining_millis})=
            tokio::time::timeout(Duration::from_secs(5),demand.next(&rs,&ro,&epoch,&observer)).await
                .map_err(|_|"Actual authenticated incoming demand unobserved")?? else{
            return Err("Actual native ingress did not publish start".into());
        };
        assert_eq!((&identity.account,&identity.local,&identity.epoch),(&ro.account,&ro.local,&epoch));
        assert!(remaining_millis>0&&remaining_millis<=15_000);
        // An Android endpoint ACK by itself cannot authorize readiness.
        assert!(!demand.finish(&rs,&ro,&epoch,&observer,&identity.token,DemandResult::Claimed).await);
        let original_claim=Arc::new(());
        let deadline={
            let state=rs.state.lock().await;
            assert!(demand.reserve_claim(&rs,&state,&ro,&epoch,&"e".repeat(32),&original_claim,Instant::now()).is_err());
            assert!(demand.reserve_claim(&rs,&state,&ro,&"f".repeat(64),&identity.token,&original_claim,Instant::now()).is_err());
            demand.reserve_claim(&rs,&state,&ro,&epoch,&identity.token,&original_claim,Instant::now())?
        };
        let claim=hosts.claim_mobile(original_claim.clone())?;
        // Actual encrypted ingress and original native singleton claim. The
        // local frame here is in memory, not physical Android Binder/FD proof.
        let mut captured=Vec::new();wire::write_local(&mut captured,&json!({"kind":"claimed"}),&[])?;
        assert!(!captured.is_empty());
        let generation={
            let state=rs.state.lock().await;
            demand.host_claimed(&rs,&state,&original_claim,Instant::now())?;
            rs.own_device_route(&state,decode_public_key(&left.device_id).map_err(|_|"Fixture peer invalid")?)
                .ok_or("Actual peer generation unavailable")?.generation
        };
        assert!(demand.finish(&rs,&ro,&epoch,&observer,&identity.token,DemandResult::Claimed).await);
        assert!(!demand.finish(&rs,&ro,&epoch,&observer,&identity.token,DemandResult::Claimed).await);
        {
            let state=rs.state.lock().await;
            let (captured,original_deadline,original_generation)=demand.take_next(&rs,&state,&ro,Instant::now())
                .ok_or("Original pending route unavailable")?;
            assert_eq!(captured,session);assert_eq!(original_deadline,deadline);assert_eq!(original_generation,generation);
            assert!(demand.take_next(&rs,&state,&ro,Instant::now()).is_none());
        }
        drop(claim);
        assert_eq!(demand.next(&rs,&ro,&epoch,&observer).await?,Some(DemandEvent::Retire{identity:identity.clone()}));
        assert!(demand.finish(&rs,&ro,&epoch,&observer,&identity.token,DemandResult::Retired).await);
        opener.retire_local(&ls,&session,&right.device_id,true,&peer).await?;

        let (next,next_peer)=opener.open(&ls,&right.device_id,Instant::now()+OP_LIMIT,&mut ll).await?;
        let Some(DemandEvent::Start{identity:successor,..})=
            tokio::time::timeout(Duration::from_secs(5),demand.next(&rs,&ro,&epoch,&observer)).await
                .map_err(|_|"Actual successor demand unobserved")?? else{return Err("No successor demand".into());};
        assert_ne!(successor.token,identity.token);
        assert!(!demand.finish(&rs,&ro,&epoch,&observer,&identity.token,DemandResult::Retired).await);
        {
            let state=rs.state.lock().await;
            assert!(demand.reserve_claim(&rs,&state,&ro,&epoch,&successor.token,&Arc::new(()),
                Instant::now()+OP_LIMIT).is_err());
        }
        assert_eq!(demand.next(&rs,&ro,&epoch,&observer).await?,Some(DemandEvent::Retire{identity:successor.clone()}));
        assert!(demand.finish(&rs,&ro,&epoch,&observer,&successor.token,DemandResult::Retired).await);
        opener.retire_local(&ls,&next,&right.device_id,true,&next_peer).await?;
        let successor_observer="f".repeat(32);
        assert!(demand.attach_observer(&ro,&epoch,&successor_observer));
        assert_eq!(demand.next(&rs,&ro,&epoch,&observer).await?,None);
        assert!(!demand.retire_observer(&epoch,&observer));
        assert!(demand.retire_observer(&epoch,&successor_observer));
        Ok(())
    }
    #[tokio::test]
    #[ignore="actual synthetic encrypted providers, native ingress/claim fixture; no physical Android or user data"]
    async fn actual_authenticated_cold_demand_original_token_deadline_and_successor(){
        let mut pair=OwnedMeshPair::new().expect("owned cold MyFM provider pair");
        let result=tokio::time::timeout(Duration::from_secs(90),exercise(&mut pair)).await;
        let cleanup=tokio::time::timeout(Duration::from_secs(75),pair.cleanup()).await;
        assert!(matches!(cleanup,Ok(Ok(()))),"owned pair cleanup: {cleanup:?}");
        assert!(matches!(result,Ok(Ok(()))),"actual cold demand fixture: {result:?}");
    }
}
