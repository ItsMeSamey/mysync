//! Provider-only durable current head metadata. No body, catalog, app receipt,
//! request history, paths or authenticated principal are persisted here.
//! Caller must authorize exact resource/owner and current peer generation.
use base64::{engine::general_purpose::STANDARD_NO_PAD,Engine as _};
use centeral_sdk::owned_body::{BodyHead,BodyRead,BodyScope,Id};
use serde::{Serialize,Serializer,Deserialize,Deserializer,ser::SerializeSeq,de::{self,Visitor,SeqAccess}};
use std::{collections::{BTreeMap,BTreeSet},fmt};

type Key=(Id,Id,Id); // account, resource incarnation, writer
pub(super) fn inactive_format(value:&bool)->bool{!*value}
fn key(h:BodyHead)->Key{(h.scope.account,h.scope.resource_incarnation,h.writer)}
#[derive(Clone,Default,PartialEq,Eq,Debug)]
pub(super) struct Ledger(BTreeMap<Key,BodyHead>);
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum Publish{Unchanged,Changed{previous:Option<BodyHead>}}
impl Ledger{
    pub(super) fn is_empty(&self)->bool{self.0.is_empty()}
    /// Structural persisted validity, not live package/roster authorization.
    /// Restore additionally binds each scope to an admitted resource
    /// incarnation of the authenticated account; unknown/malformed fails safe.
    pub(super) fn valid(&self,mut resource:impl FnMut(BodyScope)->bool)->bool{
        self.0.iter().all(|(k,h)|h.valid()&&key(*h)==*k&&resource(h.scope))
    }
    /// Called under exact live owner/resource/peer gate; never send/wake until
    /// enclosing registry persistence is durable. Same head is no mutation.
    pub(super) fn publish(&mut self,scope:BodyScope,writer:Id,roster:&BTreeSet<Id>,head:BodyHead)->Result<Publish,&'static str>{
        if !head.valid()||head.scope!=scope||head.writer!=writer||!roster.contains(&writer){return Err("body-owner");}
        let k=key(head);match self.0.get(&k){
            Some(old) if *old==head=>Ok(Publish::Unchanged),
            Some(old) if old.revision>=head.revision=>Err("body-revision"),
            _=>Ok(Publish::Changed{previous:self.0.insert(k,head)})
        }
    }
    /// Only original enclosing state transaction can rollback. Never use
    /// on uncertain post-replace durability or after subsequent publication.
    pub(super) fn rollback_exact(&mut self,head:BodyHead,previous:Option<BodyHead>)->Result<(),&'static str>{
        let k=key(head);if self.0.get(&k)!=Some(&head)||previous.is_some_and(|h|key(h)!=k||h.revision>=head.revision){return Err("body-revision");}
        match previous{Some(old)=>{self.0.insert(k,old);},None=>{self.0.remove(&k);}}Ok(())
    }
    // Internal only, invoked within exact authoritative resource retirement
    // or enrolled-device revocation state transaction, never caller request.
    // Return only removed metadata for exact precommit rollback; no body.
    pub(super) fn retire_scope(&mut self,scope:BodyScope)->Vec<BodyHead>{
        self.retire_matching(|h|h.scope==scope)
    }
    pub(super) fn retire_revoked_writer(&mut self,account:Id,writer:Id)->Vec<BodyHead>{
        self.retire_matching(|h|h.scope.account==account&&h.writer==writer)
    }
    fn retire_matching(&mut self,mut matches:impl FnMut(&BodyHead)->bool)->Vec<BodyHead>{
        let mut removed=Vec::new();self.0.retain(|_,h|{if matches(h){removed.push(*h);false}else{true}});removed
    }
    pub(super) fn restore_retired(&mut self,removed:&[BodyHead])->Result<(),&'static str>{
        let mut seen=BTreeSet::new();if removed.iter().any(|h|!h.valid()||self.0.contains_key(&key(*h))||!seen.insert(key(*h))){return Err("body-retirement");}
        for h in removed{self.0.insert(key(*h),*h);}Ok(())
    }
    pub(super) fn current(&self,scope:BodyScope,requester:Id,writer:Id,roster:&BTreeSet<Id>)->Result<Option<BodyHead>,&'static str>{
        if !scope.valid()||!roster.contains(&requester)||!roster.contains(&writer){return Err("body-owner");}
        Ok(self.0.get(&(scope.account,scope.resource_incarnation,writer)).copied())
    }
    pub(super) fn read(&self,scope:BodyScope,requester:Id,roster:&BTreeSet<Id>,read:BodyRead,max_frame:u32)->Result<BodyHead,&'static str>{
        if !read.valid(max_frame)||read.head.scope!=scope{return Err("body-owner");}
        if self.current(scope,requester,read.head.writer,roster)?!=Some(read.head){return Err("body-stale");}Ok(read.head)
    }
}
// Fixed 144 canonical bytes -> exactly 192 base64 characters per current
// writer/resource; sorted by key. Stream a sequence rather than duplicate map
// fields or unbounded per-head mutation history. Duplicate restore rejected.
impl Serialize for Ledger{
    fn serialize<S:Serializer>(&self,s:S)->Result<S::Ok,S::Error>{let mut seq=s.serialize_seq(Some(self.0.len()))?;
        for h in self.0.values(){seq.serialize_element(&STANDARD_NO_PAD.encode(h.canonical()))?;}seq.end()}
}
struct Row(BodyHead);
impl<'de> Deserialize<'de> for Row{
    fn deserialize<D:Deserializer<'de>>(d:D)->Result<Self,D::Error>{
        struct V;impl Visitor<'_> for V{type Value=Row;fn expecting(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{f.write_str("exact owned body head")}
            fn visit_str<E:de::Error>(self,s:&str)->Result<Row,E>{
                if s.len()!=192{return Err(E::custom("owned body head width"));}
                let mut bytes=[0;144];let n=STANDARD_NO_PAD.decode_slice(s,&mut bytes).map_err(|_|E::custom("owned body head encoding"))?;
                if n!=144{return Err(E::custom("owned body head width"));}
                BodyHead::decode(&bytes).map(Row).map_err(E::custom)
            }}d.deserialize_str(V)
    }
}
impl<'de> Deserialize<'de> for Ledger{
    fn deserialize<D:Deserializer<'de>>(d:D)->Result<Self,D::Error>{
        struct V;impl<'de> Visitor<'de> for V{type Value=Ledger;fn expecting(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{f.write_str("owned body current heads")}
            fn visit_seq<A:SeqAccess<'de>>(self,mut a:A)->Result<Ledger,A::Error>{let mut rows=BTreeMap::new();
                while let Some(Row(h))=a.next_element::<Row>()?{if rows.insert(key(h),h).is_some(){return Err(de::Error::custom("duplicate owned body head"));}}
                Ok(Ledger(rows))}}
        d.deserialize_seq(V)
    }
}
#[cfg(test)]mod tests{
 use super::*;
 #[test]fn constant_metadata_replacement_restart_scope_and_duplicate_reject(){
    let scope=BodyScope{account:[1;32],resource_incarnation:[2;32]};let roster=BTreeSet::from([[3;32],[5;32]]);
    let mut ledger=Ledger::default();assert!(ledger.is_empty());let mut h=BodyHead{scope,writer:[3;32],revision:1,digest:[4;32],length:20*1024*1024+64};
    for rev in 1..10001{h.revision=rev;assert!(matches!(ledger.publish(scope,h.writer,&roster,h),Ok(Publish::Changed{..})));}
    assert_eq!(ledger.publish(scope,h.writer,&roster,h),Ok(Publish::Unchanged));assert!(ledger.valid(|s|s==scope));assert!(!ledger.valid(|_|false));
    assert!(ledger.publish(BodyScope{account:[9;32],..scope},h.writer,&roster,h).is_err());assert!(ledger.publish(scope,[5;32],&roster,h).is_err());
    let serialized=serde_json::to_vec(&ledger).unwrap();assert_eq!(serialized.len(),196);let mut reopened:Ledger=serde_json::from_slice(&serialized).unwrap();assert_eq!(reopened,ledger);
    let current=BodyRead{head:h,offset:0,length:64};assert_eq!(reopened.read(scope,[5;32],&roster,current,65536),Ok(h));assert!(reopened.read(scope,[8;32],&roster,current,65536).is_err());
    let next=BodyHead{revision:10001,..h};assert_eq!(reopened.publish(scope,h.writer,&roster,next),Ok(Publish::Changed{previous:Some(h)}));assert!(reopened.read(scope,[5;32],&roster,current,65536).is_err());
    reopened.rollback_exact(next,Some(h)).unwrap();assert_eq!(reopened,ledger);assert!(reopened.rollback_exact(next,Some(h)).is_err());
    let row=STANDARD_NO_PAD.encode(h.canonical());assert!(serde_json::from_str::<Ledger>(&format!("[\"{row}\",\"{row}\"]")).is_err());
    assert!(serde_json::from_str::<Ledger>("[\"bogus\"]").is_err());
 }
}
