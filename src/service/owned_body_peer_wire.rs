//! Conditional compact frame codec for the existing live authenticated own-device
//! lane, no new socket/session/authority. Parsed fields are never caller identity.
use centeral_sdk::owned_body::{BodyHead,BodyRead,BodyReceipt,BodyScope,Id,BodyObjectRef,ChildRead,ChildReceipt,ChildSelector};
use super::owned_body_scope_wire::{self,ScopeFrame};
const MAGIC:&[u8;5]=b"COBD\x01";
const MAX_CHUNK:u32=64*1024; // existing MAX_TUNNEL_STREAM_CHUNK, NOT body cap
pub(super) type Token=[u8;16]; // unpredictable volatile operation token, peer generation scoped
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub(super) enum State{Ready,Unavailable,Retired,Stale,Failed}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub(super) enum Frame<'a>{
    Head{token:Token,head:BodyHead}, // zero token only unsolicited direct current writer notification
    Query{token:Token,scope:BodyScope,writer:Id},
    Open{token:Token,head:BodyHead}, // current head only: one FD capture per admitted token
    Read{token:Token,range:BodyRead},
    Chunk{token:Token,offset:u64,bytes:&'a[u8]},
    RangeDone{token:Token,offset:u64,length:u32}, // never means full body imported
    State{token:Token,state:State},
    Close{token:Token},
    Receipt{token:Token,receipt:BodyReceipt}, // authenticated app durable import, not range completion
    OpenChild{token:Token,object:BodyObjectRef}, // actual source app validates catalog membership
    ReadChild{token:Token,range:ChildRead},
    ReceiptChild{token:Token,receipt:ChildReceipt},
    OpenChildByKey{token:Token,selector:ChildSelector},
    ChildOpened{token:Token,object:BodyObjectRef}, // only after actual source membership/captured FD
    Scope{token:Token,frame:ScopeFrame<'a>},
}
pub(super) fn recognized(raw:&[u8])->bool{raw.starts_with(&MAGIC[..4])}
fn nz(t:Token)->bool{t!=[0;16]}
fn exact<const N:usize>(raw:&[u8])->Result<[u8;N],&'static str>{raw.try_into().map_err(|_|"owned-body-frame-width")}
fn range_shape(offset:u64,len:u32)->bool{len>0&&len<=MAX_CHUNK&&offset.checked_add(u64::from(len)).is_some()}
pub(super) fn decode(raw:&[u8])->Result<Frame<'_>,&'static str>{
    if !raw.starts_with(MAGIC)||raw.len()<22{return Err("owned-body-frame");}
    let token:Token=exact(&raw[6..22])?;let p=&raw[22..];
    if !matches!(raw[5],1|15)&&!nz(token){return Err("owned-body-token");}
    Ok(match raw[5]{
        1=>Frame::Head{token,head:BodyHead::decode(p)?},
        2=>{let p=exact::<96>(p)?;let scope=BodyScope::decode(&p[..64])?;let writer:Id=exact(&p[64..])?;if writer==[0;32]{return Err("owned-body-writer");}Frame::Query{token,scope,writer}},
        3=>Frame::Open{token,head:BodyHead::decode(p)?},
        4=>Frame::Read{token,range:BodyRead::decode(p,MAX_CHUNK)?},
        5=>{if p.len()<9||p.len()>8+MAX_CHUNK as usize{return Err("owned-body-range");}let offset=u64::from_be_bytes(exact(&p[..8])?);let bytes=&p[8..];if !range_shape(offset,bytes.len() as u32){return Err("owned-body-range");}Frame::Chunk{token,offset,bytes}},
        6=>{let p=exact::<12>(p)?;let offset=u64::from_be_bytes(exact(&p[..8])?);let length=u32::from_be_bytes(exact(&p[8..])?);if !range_shape(offset,length){return Err("owned-body-range");}Frame::RangeDone{token,offset,length}},
        7=>{let p=exact::<1>(p)?;let state=match p[0]{1=>State::Ready,2=>State::Unavailable,3=>State::Retired,4=>State::Stale,5=>State::Failed,_=>return Err("owned-body-state")};Frame::State{token,state}},
        8=>{if !p.is_empty(){return Err("owned-body-frame-width");}Frame::Close{token}},
        9=>Frame::Receipt{token,receipt:BodyReceipt::decode(p)?},
        10=>Frame::OpenChild{token,object:BodyObjectRef::decode(p)?},
        11=>Frame::ReadChild{token,range:ChildRead::decode(p,MAX_CHUNK)?},
        12=>Frame::ReceiptChild{token,receipt:ChildReceipt::decode(p)?},
        13=>Frame::OpenChildByKey{token,selector:ChildSelector::decode(p)?},
        14=>Frame::ChildOpened{token,object:BodyObjectRef::decode(p)?},
        15|16=>Frame::Scope{token,frame:owned_body_scope_wire::decode(raw[5],p)?},
        _=>return Err("owned-body-frame-tag"),
    })
}
/// One allocation per outbound frame, existing send_own_device_bytes owns
/// transport accounting/backpressure. Decoder borrows body bytes in place.
pub(super) fn encode(frame:Frame<'_>)->Result<Vec<u8>,&'static str>{
    let (tag,token,len)=match frame{
        Frame::Head{token,..}=>(1,token,144),Frame::Query{token,..}=>(2,token,96),Frame::Open{token,..}=>(3,token,144),Frame::Read{token,..}=>(4,token,156),
        Frame::Chunk{token,bytes,..}=>{if bytes.is_empty()||bytes.len()>MAX_CHUNK as usize{return Err("owned-body-range");}(5,token,8+bytes.len())},
        Frame::RangeDone{token,..}=>(6,token,12),Frame::State{token,..}=>(7,token,1),Frame::Close{token}=>(8,token,0),Frame::Receipt{token,..}=>(9,token,208),Frame::OpenChild{token,..}=>(10,token,216),Frame::ReadChild{token,..}=>(11,token,228),Frame::ReceiptChild{token,..}=>(12,token,280),Frame::OpenChildByKey{token,..}=>(13,token,176),Frame::ChildOpened{token,..}=>(14,token,216),Frame::Scope{token,frame}=>(frame.tag(),token,frame.width()?),};
    let mut out=Vec::with_capacity(22+len);out.extend_from_slice(MAGIC);out.push(tag);out.extend_from_slice(&token);
    match frame{
        Frame::Head{head,..}|Frame::Open{head,..}=>out.extend_from_slice(&head.canonical()),
        Frame::Query{scope,writer,..}=>{out.extend_from_slice(&scope.account);out.extend_from_slice(&scope.resource_incarnation);out.extend_from_slice(&writer);},
        Frame::Read{range,..}=>out.extend_from_slice(&range.canonical()),
        Frame::Chunk{offset,bytes,..}=>{out.extend_from_slice(&offset.to_be_bytes());out.extend_from_slice(bytes);},
        Frame::RangeDone{offset,length,..}=>{out.extend_from_slice(&offset.to_be_bytes());out.extend_from_slice(&length.to_be_bytes());},
        Frame::State{state,..}=>out.push(match state{State::Ready=>1,State::Unavailable=>2,State::Retired=>3,State::Stale=>4,State::Failed=>5}),
        Frame::Close{..}=>{},Frame::Receipt{receipt,..}=>out.extend_from_slice(&receipt.canonical()),Frame::OpenChild{object,..}=>out.extend_from_slice(&object.canonical()),Frame::ReadChild{range,..}=>out.extend_from_slice(&range.canonical()),Frame::ReceiptChild{receipt,..}=>out.extend_from_slice(&receipt.canonical()),Frame::OpenChildByKey{selector,..}=>out.extend_from_slice(&selector.canonical()),Frame::ChildOpened{object,..}=>out.extend_from_slice(&object.canonical()),Frame::Scope{frame,..}=>frame.encode(&mut out)?,
    }
    // Same structural decoder gate on send, does not authenticate any fields.
    decode(&out)?;Ok(out)
}
#[cfg(test)]mod tests{
 use super::*;
 #[test]fn strict_wire_and_borrowed_bounded_chunk(){
    let scope=BodyScope{account:[1;32],resource_incarnation:[2;32]};let head=BodyHead{scope,writer:[3;32],revision:1,digest:[4;32],length:20*1024*1024+64};let token=[5;16];let data=[6;MAX_CHUNK as usize];let object=BodyObjectRef{catalog:head,child_key:[7;32],digest:[8;32],length:48*1024*1024+17};
    let key=owned_body_scope_wire::ScopeKey{app:"synthetic.owner",resource:"account-only-v1:mysync-owned-operations-v1:operations"};
    let claim=ScopeFrame::Claim{key,scope,predecessor:[0;32],retired:false};
    let query=ScopeFrame::Query{key};
    let frames=[Frame::Head{token:[0;16],head},Frame::Head{token,head},Frame::Query{token,scope,writer:head.writer},Frame::Open{token,head},Frame::Read{token,range:BodyRead{head,offset:0,length:MAX_CHUNK}},Frame::Chunk{token,offset:0,bytes:&data},Frame::RangeDone{token,offset:0,length:MAX_CHUNK},Frame::State{token,state:State::Unavailable},Frame::Close{token},Frame::Receipt{token,receipt:BodyReceipt{head,recipient:[8;32],durable_import:[9;32]}},Frame::OpenChild{token,object},Frame::ReadChild{token,range:ChildRead{object,offset:0,length:MAX_CHUNK}},Frame::ReceiptChild{token,receipt:ChildReceipt{object,recipient:[8;32],durable_import:[9;32]}},Frame::OpenChildByKey{token,selector:ChildSelector{catalog:head,child_key:object.child_key}},Frame::ChildOpened{token,object},Frame::Scope{token:[0;16],frame:claim},Frame::Scope{token,frame:query}];
    for frame in frames{let bytes=encode(frame).unwrap();assert_eq!(decode(&bytes),Ok(frame));assert!(recognized(&bytes));if let Frame::Chunk{bytes:chunk,..}=decode(&bytes).unwrap(){assert_eq!(chunk.as_ptr(),bytes[30..].as_ptr());}let mut malformed=bytes.clone();malformed.push(0);assert!(decode(&malformed).is_err());}
    assert!(recognized(b"COBD"));assert!(decode(b"COBD").is_err());assert!(recognized(b"COBD\x02"));assert!(decode(b"COBD\x02").is_err());assert!(!recognized(b"COBX"));
    assert!(encode(Frame::Close{token:[0;16]}).is_err());assert!(encode(Frame::Scope{token:[0;16],frame:query}).is_err());assert!(encode(Frame::Chunk{token,offset:u64::MAX,bytes:&data}).is_err());assert!(encode(Frame::Read{token,range:BodyRead{head,offset:head.length,length:1}}).is_err());
 }
}

#[cfg(test)]
#[test]
fn actual_sdk_app_side_operation_and_explicit_local_mode_contract(){
    use centeral_sdk::owned_body::{OperationHeader,OperationFeed,operation_genesis};
    use centeral_sdk::owned_body_local::LocalCommand;
    use centeral_sdk::resource_exchange::{self,APP_OWNED_OPERATIONS,MAIL_OWNER};
    let scope=BodyScope{account:[1;32],resource_incarnation:[2;32]};let writer=[3;32];let genesis=operation_genesis(scope,writer);
    let op=OperationHeader{scope,writer,sequence:1,previous_chain:genesis,body_digest:[4;32],body_length:73,before_hash:Some([5;32]),after_hash:Some([6;32]),dependencies_digest:None};
    assert_eq!(OperationHeader::decode(&op.canonical()),Ok(op));let chain=op.next_chain().unwrap();
    let feed=OperationFeed{scope,writer,checkpoint:None,upper:1,chain};assert_eq!(OperationFeed::decode(&feed.canonical()),Ok(feed));
    // Opaque encrypted body metadata, not plaintext descriptor bytes.
    let head=BodyHead{scope,writer,revision:1,digest:[7;32],length:313};assert!(feed.matches_outer_identity(head));
    let object=BodyObjectRef{catalog:head,child_key:[8;32],digest:[9;32],length:73};let command=LocalCommand::OpenChild(object);let mut bytes=Vec::new();command.write(&mut bytes).unwrap();assert_eq!(LocalCommand::read(&mut bytes.as_slice()),Ok(command));
    let selector=ChildSelector{catalog:head,child_key:object.child_key};assert!(selector.matches(object));assert!(!selector.matches(BodyObjectRef{catalog:BodyHead{revision:2,..head},..object}));let command=LocalCommand::OpenChildByKey(selector);let mut bytes=Vec::new();command.write(&mut bytes).unwrap();assert_eq!(bytes.len(),177);assert_eq!(LocalCommand::read(&mut bytes.as_slice()),Ok(command));
    let account="1".repeat(64);let epoch="2".repeat(64);let mut bytes=Vec::new();resource_exchange::write_android_confirmation(&mut bytes,APP_OWNED_OPERATIONS,Some((&account,&epoch))).unwrap();
    assert_eq!(resource_exchange::read_android_confirmation_mode_checked(&mut bytes.as_slice(),&[APP_OWNED_OPERATIONS],&account,&epoch,|_|Ok(())),Ok(APP_OWNED_OPERATIONS));
    assert!(resource_exchange::read_android_confirmation_mode_checked(&mut bytes.as_slice(),&[MAIL_OWNER],&account,&epoch,|_|Ok(())).is_err());
}
