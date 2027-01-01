//! One volatile pending current-head hint per exact scope/writer, never
//! provider history/payload. Actual service actor owns this under the same
//! state mutation/queue admission gate. Restart reconstructs current metadata
//! from the durable ledger when existing authenticated peer/app connects.
use centeral_sdk::owned_body::{BodyHead,BodyScope,Id};
use super::owned_body_commit::Commit;
use std::collections::BTreeMap;
type Key=(Id,Id,Id);
fn key(head:BodyHead)->Key{(head.scope.account,head.scope.resource_incarnation,head.writer)}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub(super) enum Destination{ExistingPeerNotification,LocalAppInvalidation}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub(super) struct Hint{
    pub head:BodyHead,pub destination:Destination,
}
#[derive(Default)]pub(super) struct WakeDebt{pending:BTreeMap<Key,Hint>}
impl WakeDebt{
    // Call only after exact current authenticated owner/state commit, including
    // VisibleUncertain. No callback or event is emitted in this primitive.
    pub(super) fn record(&mut self,head:BodyHead,local:Id,commit:Commit)->Result<(),&'static str>{
        if !head.valid()||local==[0;32]{return Err("owned-body-wake-head");}
        if commit==Commit::Unchanged{return Ok(());}
        let hint=Hint{head,destination:if head.writer==local{Destination::ExistingPeerNotification}else{Destination::LocalAppInvalidation}};
        let k=key(head);
        if let Some(old)=self.pending.get(&k){
            if old.head.revision>head.revision||(old.head.revision==head.revision&&old!=&hint){return Err("owned-body-wake-order");}
        }
        self.pending.insert(k,hint);Ok(())
    }
    // The actual global registry directory barrier confirms ALL visible
    // current heads, even if a different scope's later commit supplied it.
    // Recheck exact active scope, roster, owner and current head under the
    // live queue gate; don't emit a stale hint or report planned as delivered.
    pub(super) fn next(&self,registry_confirmed:bool,mut current:impl FnMut(Hint)->bool)->Option<Hint>{
        if !registry_confirmed{return None;}
        self.pending.values().copied().find(|h|current(*h))
    }
    // Call only after the exact hint was accepted by the existing coalesced
    // notification/app invalidation queue under live generation authority.
    // A late stale queue result cannot clear a newer current hint.
    pub(super) fn accepted(&mut self,hint:Hint)->bool{
        let k=key(hint.head);
        if self.pending.get(&k)!=Some(&hint){return false;}
        self.pending.remove(&k);true
    }
    // Explicit exact account/scope/peer retire event only; no timer/idle scan.
    pub(super) fn retire_scope(&mut self,scope:BodyScope){
        self.pending.retain(|(account,incarnation,_),_|*account!=scope.account||*incarnation!=scope.resource_incarnation);
    }
    pub(super) fn retire_writer(&mut self,scope:BodyScope,writer:Id){
        self.pending.remove(&(scope.account,scope.resource_incarnation,writer));
    }
}
#[cfg(test)]mod tests{
    use super::*;
    #[test]fn volatile_wake_debt_coalesces_uncertain_current_heads_without_echo(){
        let scope=BodyScope{account:[1;32],resource_incarnation:[2;32]};let local=[3;32];let peer=[4;32];
        let h=BodyHead{scope,writer:local,revision:1,digest:[5;32],length:64};
        let mut debt=WakeDebt::default();debt.record(h,local,Commit::VisibleUncertain).unwrap();
        assert_eq!(debt.next(false,|_|true),None);
        let a=debt.next(true,|_|true).unwrap();assert_eq!(a.destination,Destination::ExistingPeerNotification);
        assert_eq!(debt.next(true,|_|false),None); // current/generation not admitted
        let newer=BodyHead{revision:2,digest:[6;32],..h};debt.record(newer,local,Commit::VisibleUncertain).unwrap();
        assert!(!debt.accepted(a));assert!(debt.record(h,local,Commit::Durable).is_err());
        let inbound=BodyHead{writer:peer,revision:1,digest:[7;32],..h};debt.record(inbound,local,Commit::Durable).unwrap();
        assert_eq!(debt.pending.len(),2);
        let a=debt.next(true,|x|x.head==newer).unwrap();assert_eq!(a.destination,Destination::ExistingPeerNotification);
        assert!(debt.accepted(a));assert!(!debt.accepted(a));
        debt.record(newer,local,Commit::Unchanged).unwrap();assert_eq!(debt.pending.len(),1);
        let b=debt.next(true,|_|true).unwrap();assert_eq!(b.destination,Destination::LocalAppInvalidation);
        debt.retire_writer(scope,peer);assert!(!debt.accepted(b));assert!(debt.next(true,|_|true).is_none());
        debt.record(newer,local,Commit::RecoveredDurable).unwrap();assert_eq!(debt.pending.len(),1);
        debt.retire_scope(scope);assert!(debt.pending.is_empty());
    }
}
