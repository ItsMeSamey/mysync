//! Selected own-device reviewed READ readiness. No root identity/path on peer wire.
use serde::{Deserialize,Serialize};
pub const APP:&str="centeral.shared-folders";
pub fn lower_hex(value:&str,len:usize)->bool{
    value.len()==len&&value.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))
}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query{
    pub request_id:String,pub account:String,pub requester_device:String,pub host_device:String,
}
impl Query{pub fn valid(&self)->bool{
    lower_hex(&self.request_id,32)&&lower_hex(&self.account,64)&&lower_hex(&self.requester_device,64)&&
        lower_hex(&self.host_device,64)&&self.requester_device!=self.host_device
}}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(rename_all="snake_case")]
pub enum State{Ready,SetupRequired,Starting,Unavailable,Unknown,Unsupported}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(rename_all="snake_case")]
pub enum Reason{
    VerifiedRoot,NoReviewedRoot,GrantChanged,RootUnavailable,ColdRetirementPending,
    HostStarting,OwnerChanged,RouteUnavailable,RegistrationChanged,OriginalUnobserved,
    DuplicateOriginal,PeerUnsupported,Busy,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome{pub state:State,pub reason:Reason}
impl Outcome {
    pub const fn new(state:State,reason:Reason)->Self{Self{state,reason}}
    pub fn valid(self)->bool{matches!((self.state,self.reason),
        (State::Ready,Reason::VerifiedRoot)|(State::SetupRequired,Reason::NoReviewedRoot|Reason::GrantChanged)|
        (State::Starting,Reason::HostStarting)|(State::Unavailable,Reason::RootUnavailable|Reason::ColdRetirementPending|
        Reason::OwnerChanged|Reason::RouteUnavailable|Reason::RegistrationChanged|Reason::Busy)|
        (State::Unknown,Reason::OriginalUnobserved|Reason::DuplicateOriginal)|(State::Unsupported,Reason::PeerUnsupported))}
    pub fn peer_valid(self)->bool{self.valid()&&!matches!(self.state,State::Unknown|State::Unsupported)}
}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply{pub query:Query,pub outcome:Outcome}
impl Reply{pub fn valid(&self)->bool{self.query.valid()&&self.outcome.peer_valid()}}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request{pub request_id:String,pub device_id:String}
impl Request{pub fn valid(&self)->bool{lower_hex(&self.request_id,32)&&lower_hex(&self.device_id,64)}}
#[derive(Clone,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt{pub request_id:String,pub device_id:String,pub outcome:Outcome}
impl Receipt{pub fn matches(&self,request:&Request)->bool{
    request.valid()&&self.request_id==request.request_id&&self.device_id==request.device_id&&self.outcome.valid()
}}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn exact_shape_route_and_reason(){
        let query=Query{request_id:"a".repeat(32),account:"b".repeat(64),requester_device:"c".repeat(64),host_device:"d".repeat(64)};
        let reply=Reply{query:query.clone(),outcome:Outcome::new(State::Ready,Reason::VerifiedRoot)};
        assert!(reply.valid());
        assert!(!Reply{query:Query{host_device:query.requester_device.clone(),..query.clone()},outcome:reply.outcome}.valid());
        assert!(!Reply{query:query.clone(),outcome:Outcome::new(State::Ready,Reason::RootUnavailable)}.valid());
        assert!(!Reply{query,outcome:Outcome::new(State::Unknown,Reason::OriginalUnobserved)}.valid());
    }
}
