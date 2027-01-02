//! Mode12 local typed control framing only after original ORE1/ORE2 confirmation.
//! Specialized first owner resource is derived by provider (not a caller app ID,
//! resource selector, package/signer, peer identity or path). No app semantic
//! operations on this boundary. App-owned FD handoff requires separately reviewed
//! actual ancillary/PFD authority. Source/recipient stream tokens volatile.
use crate::{BodyHead,BodyRead,BodyReceipt,BodyObjectRef,ChildRead,ChildReceipt,ChildSelector,Id};
use std::io::{Read,Write};
pub const MAX_BODY_CHUNK:u32=64*1024;
pub type Token=[u8;16];
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub enum LocalCommand{
    Describe, // exact internally selected scope and current enrolled roster/head(s)
    Publish(BodyHead), // actual source descriptor proof separate, owner/writer derived
    FetchHead(Id), // requested writer only, actual same-account roster gate
    Open(BodyHead),
    OpenChild(BodyObjectRef),
    Read(Token,BodyRead),
    ReadChild(Token,ChildRead),
    Close(Token),
    Receipt(Token,BodyReceipt),
    ReceiptChild(Token,ChildReceipt),
    ServeDemand(Token), // actual source app owner wake and original admitted demand
    OpenChildByKey(ChildSelector), // typed current source resolution + original FD lease
    NextDemand, // drain actual coalesced source wake, no idle polling
    ConfirmReceipt(Token,Id), // exact source durable watermark confirmation; no application body
    ReceiptCompleteFeed(Token,BodyReceipt), // app-authenticated entire exact feed prefix; not catalog-only
}
fn token(raw:&[u8])->Result<Token,&'static str>{let x:Token=raw.try_into().map_err(|_|"owned body token")?;if x==[0;16]{return Err("owned body token");}Ok(x)}
fn writer(raw:&[u8])->Result<Id,&'static str>{let x:Id=raw.try_into().map_err(|_|"owned body writer")?;if x==[0;32]{return Err("owned body writer");}Ok(x)}
impl LocalCommand{
    pub fn read(input:&mut impl Read)->Result<Self,&'static str>{
        fn fixed<const N:usize>(input:&mut impl Read)->Result<[u8;N],&'static str>{let mut bytes=[0;N];input.read_exact(&mut bytes).map_err(|_|"owned body local closed")?;Ok(bytes)}
        let tag=fixed::<1>(input)?[0];Ok(match tag{
            1=>Self::Describe,2=>Self::Publish(BodyHead::decode(&fixed::<144>(input)?)?),3=>Self::FetchHead(writer(&fixed::<32>(input)?)?),4=>Self::Open(BodyHead::decode(&fixed::<144>(input)?)?),5=>Self::OpenChild(BodyObjectRef::decode(&fixed::<216>(input)?)?),
            6=>Self::Read(token(&fixed::<16>(input)?)?,BodyRead::decode(&fixed::<156>(input)?,MAX_BODY_CHUNK)?),7=>Self::ReadChild(token(&fixed::<16>(input)?)?,ChildRead::decode(&fixed::<228>(input)?,MAX_BODY_CHUNK)?),8=>Self::Close(token(&fixed::<16>(input)?)?),9=>Self::Receipt(token(&fixed::<16>(input)?)?,BodyReceipt::decode(&fixed::<208>(input)?)?),10=>Self::ReceiptChild(token(&fixed::<16>(input)?)?,ChildReceipt::decode(&fixed::<280>(input)?)?),11=>Self::ServeDemand(token(&fixed::<16>(input)?)?),12=>Self::OpenChildByKey(ChildSelector::decode(&fixed::<176>(input)?)?),13=>Self::NextDemand,14=>{let t=token(&fixed::<16>(input)?)?;let d=fixed::<32>(input)?;if d==[0;32]{return Err("owned terminal receipt confirmation")}Self::ConfirmReceipt(t,d)},15=>Self::ReceiptCompleteFeed(token(&fixed::<16>(input)?)?,BodyReceipt::decode(&fixed::<208>(input)?)?),_=>return Err("owned body local op")})
    }
    pub fn write(self,output:&mut impl Write)->Result<(),&'static str>{
        // One bounded stack command, no body payload or app identity in header.
        let mut bytes=[0;297];let len=match self{
            Self::Describe=>{bytes[0]=1;1},Self::Publish(h)=>{bytes[0]=2;bytes[1..145].copy_from_slice(&h.canonical());145},Self::FetchHead(w)=>{bytes[0]=3;bytes[1..33].copy_from_slice(&w);33},Self::Open(h)=>{bytes[0]=4;bytes[1..145].copy_from_slice(&h.canonical());145},Self::OpenChild(c)=>{bytes[0]=5;bytes[1..217].copy_from_slice(&c.canonical());217},
            Self::Read(t,r)=>{bytes[0]=6;bytes[1..17].copy_from_slice(&t);bytes[17..173].copy_from_slice(&r.canonical());173},Self::ReadChild(t,r)=>{bytes[0]=7;bytes[1..17].copy_from_slice(&t);bytes[17..245].copy_from_slice(&r.canonical());245},Self::Close(t)=>{bytes[0]=8;bytes[1..17].copy_from_slice(&t);17},Self::Receipt(t,r)=>{bytes[0]=9;bytes[1..17].copy_from_slice(&t);bytes[17..225].copy_from_slice(&r.canonical());225},Self::ReceiptChild(t,r)=>{bytes[0]=10;bytes[1..17].copy_from_slice(&t);bytes[17..297].copy_from_slice(&r.canonical());297},Self::ServeDemand(t)=>{bytes[0]=11;bytes[1..17].copy_from_slice(&t);17},Self::OpenChildByKey(c)=>{bytes[0]=12;bytes[1..177].copy_from_slice(&c.canonical());177},Self::NextDemand=>{bytes[0]=13;1},Self::ConfirmReceipt(t,d)=>{bytes[0]=14;bytes[1..17].copy_from_slice(&t);bytes[17..49].copy_from_slice(&d);49},Self::ReceiptCompleteFeed(t,r)=>{bytes[0]=15;bytes[1..17].copy_from_slice(&t);bytes[17..225].copy_from_slice(&r.canonical());225}};
        let mut check=&bytes[..len];if Self::read(&mut check)?!=self||!check.is_empty(){return Err("owned body local op");}output.write_all(&bytes[..len]).and_then(|_|output.flush()).map_err(|_|"owned body local closed")
    }
}
#[cfg(test)]mod tests{
use super::*;use crate::BodyScope;
#[test]fn exact_modes_framing_no_caller_owner_and_sequential_operations(){
 let scope=BodyScope{account:[1;32],resource_incarnation:[2;32]};let head=BodyHead{scope,writer:[3;32],revision:1,digest:[4;32],length:249};let object=BodyObjectRef{catalog:head,child_key:[5;32],digest:[6;32],length:48*1024*1024+17};let t=[7;16];let commands=[LocalCommand::Describe,LocalCommand::Publish(head),LocalCommand::FetchHead(head.writer),LocalCommand::Open(head),LocalCommand::OpenChild(object),LocalCommand::Read(t,BodyRead{head,offset:0,length:64}),LocalCommand::ReadChild(t,ChildRead{object,offset:0,length:MAX_BODY_CHUNK}),LocalCommand::Close(t),LocalCommand::Receipt(t,BodyReceipt{head,recipient:[8;32],durable_import:[9;32]}),LocalCommand::ReceiptChild(t,ChildReceipt{object,recipient:[8;32],durable_import:[9;32]}),LocalCommand::ServeDemand(t),LocalCommand::OpenChildByKey(ChildSelector{catalog:head,child_key:object.child_key}),LocalCommand::NextDemand];
 let mut bytes=Vec::new();for c in commands{c.write(&mut bytes).unwrap();}let mut input=bytes.as_slice();for c in commands{assert_eq!(LocalCommand::read(&mut input),Ok(c));}assert!(input.is_empty());assert!(LocalCommand::read(&mut &[255][..]).is_err());assert!(LocalCommand::Close([0;16]).write(&mut Vec::new()).is_err());assert!(LocalCommand::FetchHead([0;32]).write(&mut Vec::new()).is_err());
}
}
#[cfg(test)]mod complete_feed_tests{
    use super::*;use crate::BodyScope;
    #[test]fn complete_feed_command_distinct_same_width_and_exact_token(){
        let head=BodyHead{scope:BodyScope{account:[1;32],resource_incarnation:[2;32]},writer:[3;32],revision:1,digest:[4;32],length:64};
        let t=[5;16];let r=BodyReceipt{head,recipient:[6;32],durable_import:[7;32]};
        let command=LocalCommand::ReceiptCompleteFeed(t,r);
        let mut complete=Vec::new();let mut catalog=Vec::new();
        command.write(&mut complete).unwrap();LocalCommand::Receipt(t,r).write(&mut catalog).unwrap();
        assert_eq!(complete.len(),225);assert_eq!(complete[0],15);assert_eq!(&complete[1..],&catalog[1..]);assert_ne!(complete,catalog);
        for n in 0..complete.len(){assert!(LocalCommand::read(&mut &complete[..n]).is_err());}
        let mut malformed=complete.clone();malformed[1..17].fill(0);assert!(LocalCommand::read(&mut malformed.as_slice()).is_err());
        malformed=complete.clone();malformed[193..225].fill(0);assert!(LocalCommand::read(&mut malformed.as_slice()).is_err());
        LocalCommand::Describe.write(&mut complete).unwrap();let mut input=complete.as_slice();
        assert_eq!(LocalCommand::read(&mut input),Ok(command));assert_eq!(LocalCommand::read(&mut input),Ok(LocalCommand::Describe));assert!(input.is_empty());
    }
}
