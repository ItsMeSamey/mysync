//! Reconstructible control-plane state invalidation only. Not app messages,
//! notification delivery receipts, ordered transient session bytes or app
//! operations. Actual owner scope/provider generation verified by caller;
//! subscribe before snapshot. No per-app cloned durable event payload history.
use serde::{Deserialize,Serialize};
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub(super) enum Kind{Connection,Device,Group,Resource,Session,Tunnel,Account}
impl Kind{fn index(self)->usize{match self{Self::Connection=>0,Self::Device=>1,Self::Group=>2,Self::Resource=>3,Self::Session=>4,Self::Tunnel=>5,Self::Account=>6}}}
const ALL:u8=0b0111_1111;
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq,Serialize,Deserialize)]pub(super) struct Ledger{generation:u64,changed:[u64;7]}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub(super) struct Update{pub generation:u64,pub categories:u8}
impl Ledger{
    pub(super) fn valid(self)->bool{self.changed.into_iter().all(|x|x<=self.generation)}
    /// Caller executes in same exact state mutation transaction and only when
    /// actual authoritative current state changed. No-op => no bump/write/wake.
    pub(super) fn mark(&mut self,kinds:&[Kind])->Result<Option<Ledger>,&'static str>{
        if kinds.is_empty(){return Ok(None);}if !self.valid(){return Err("state-invalidation");}
        let old=*self;let next=self.generation.checked_add(1).ok_or("state-invalidation generation exhausted")?;
        for &kind in kinds{self.changed[kind.index()]=next;}self.generation=next;Ok(Some(old))
    }
    /// Exact transaction rollback ONLY before known failed commit, never
    /// after unconfirmed replacement or subsequent mutation.
    pub(super) fn rollback_exact(&mut self,expected:Ledger,old:Ledger)->Result<(),&'static str>{
        if *self!=expected||!old.valid()||old.generation.checked_add(1)!=Some(expected.generation){return Err("state-invalidation rollback");}*self=old;Ok(())
    }
    /// `allowed` derived from original current verified owner capabilities,
    /// not caller claim. New owner/provider epoch or unknown cursor requires
    /// complete current snapshot. A coalesced bit is a hint, not body/message.
    pub(super) fn after(self,after:u64,same_epoch:bool,allowed:u8)->Result<Update,&'static str>{
        if !self.valid()||allowed&!ALL!=0{return Err("state-invalidation");}
        if !same_epoch||after>self.generation{return Ok(Update{generation:self.generation,categories:allowed});}
        let mut bits=0;for (i,seq) in self.changed.into_iter().enumerate(){if seq>after{bits|=1<<i;}}
        Ok(Update{generation:self.generation,categories:bits&allowed})
    }
}
#[cfg(test)]mod tests{
use super::*;
#[test]fn fixed_generation_coalesces_10000_state_changes_and_epoch_recovers(){
 let mut ledger=Ledger::default();assert_eq!(ledger.mark(&[]),Ok(None));let initial=ledger.after(0,false,ALL).unwrap();assert_eq!(initial.categories,ALL);
 for _ in 0..10000{ledger.mark(&[Kind::Device,Kind::Resource]).unwrap();}let latest=ledger.after(0,true,ALL).unwrap();assert_eq!(latest.generation,10000);assert_eq!(latest.categories,(1<<Kind::Device.index())|(1<<Kind::Resource.index()));
 assert_eq!(ledger.after(10000,true,ALL).unwrap().categories,0);assert_eq!(ledger.after(10000,false,ALL).unwrap().categories,ALL);assert_eq!(ledger.after(10001,true,1).unwrap().categories,1);assert!(ledger.after(0,true,128).is_err());
 let old=ledger.mark(&[Kind::Connection,Kind::Device,Kind::Group,Kind::Resource,Kind::Session,Kind::Tunnel,Kind::Account]).unwrap().unwrap();let changed=ledger;assert_eq!(ledger.after(10000,true,ALL).unwrap().categories,ALL);ledger.rollback_exact(changed,old).unwrap();assert_eq!(ledger.generation,10000);
 let raw=serde_json::to_vec(&ledger).unwrap();let restored:Ledger=serde_json::from_slice(&raw).unwrap();assert_eq!(restored,ledger);assert!(raw.len()<120);
 let mut exhausted=Ledger{generation:u64::MAX,changed:[0;7]};assert!(exhausted.mark(&[Kind::Device]).is_err());assert_eq!(exhausted.generation,u64::MAX);
}
}
