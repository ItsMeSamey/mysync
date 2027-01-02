//! Authenticated local mode12 replies; this codec never grants authority.
//! Each reply is checked against the exact original request/owner/transport.
//! Provider's existing roster limit (256) bounds the only variable metadata.
//! Payload chunks use caller-provided buffer, at most one actual frame.
use crate::{BodyHead,BodyScope,BodyObjectRef,ChildSelector,Id,TerminalReceipt,BodyReceipt,ChildReceipt};
use crate::owned_body_local::{Token,MAX_BODY_CHUNK};
use std::{collections::BTreeSet,io::{Read,Write}};
const MAX_DEVICES:usize=256;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub enum ReplyStatus{Applied=1,Unchanged=2,RecoveredDurable=3,Deferred=4,Denied=5,Stale=6}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub enum DemandSelector{Head(BodyHead),Child(BodyObjectRef),ChildByKey(ChildSelector)}
#[derive(Clone,Debug,PartialEq,Eq)]pub enum Reply{
    Status(ReplyStatus),
    // Exact current enrolled devices, including local once. No display-name
    // or app-private metadata, no caller-supplied identity or provider body.
    Scope{scope:BodyScope,local:Id,roster:Vec<Id>},
    Head(Option<BodyHead>),
    OpenHead{token:Token,head:BodyHead},
    OpenChild{token:Token,object:BodyObjectRef},
    Demand(Option<(Token,DemandSelector)>),
    TerminalReceipt{token:Token,receipt:TerminalReceipt}, // original source owner, not a new read demand
    // Source transfer bytes follow exact header. Range completion is NOT
    // app durable import; a separate original app receipt is required.
    Chunk{token:Token,offset:u64,length:u32},
    RangeDone{token:Token,next:u64},
}
fn read<const N:usize>(i:&mut impl Read)->Result<[u8;N],&'static str>{let mut b=[0;N];i.read_exact(&mut b).map_err(|_|"owned body reply closed")?;Ok(b)}
fn write(o:&mut impl Write,b:&[u8])->Result<(),&'static str>{o.write_all(b).map_err(|_|"owned body reply closed")}
fn token(t:Token)->Result<Token,&'static str>{if t==[0;16]{Err("owned body reply token")}else{Ok(t)}}
fn scope_valid(scope:BodyScope,local:Id,roster:&[Id])->bool{
    scope.account!=[0;32]&&scope.resource_incarnation!=[0;32]&&local!=[0;32]&&roster.len()<=MAX_DEVICES
        &&roster.contains(&local)&&roster.iter().all(|id|*id!=[0;32])&&roster.iter().copied().collect::<BTreeSet<_>>().len()==roster.len()
}
fn chunk_valid(t:Token,offset:u64,len:u32)->bool{token(t).is_ok()&&len>0&&len<=MAX_BODY_CHUNK&&offset.checked_add(u64::from(len)).is_some()}
impl Reply{
    /// Consumes exact header only; caller reads Chunk into a bounded existing
    /// buffer using read_payload, then checks original range/token/offset.
    pub fn read(input:&mut impl Read)->Result<Self,&'static str>{
        Ok(match read::<1>(input)?[0]{
            1=>Self::Status(match read::<1>(input)?[0]{1=>ReplyStatus::Applied,2=>ReplyStatus::Unchanged,3=>ReplyStatus::RecoveredDurable,4=>ReplyStatus::Deferred,5=>ReplyStatus::Denied,6=>ReplyStatus::Stale,_=>return Err("owned body reply status")}),
            2=>{let scope=BodyScope{account:read(input)?,resource_incarnation:read(input)?};let local=read(input)?;
                let count=usize::from(u16::from_be_bytes(read(input)?));if count==0||count>MAX_DEVICES{return Err("owned body reply roster");}
                let mut roster=Vec::with_capacity(count);for _ in 0..count{roster.push(read(input)?);}if !scope_valid(scope,local,&roster){return Err("owned body reply roster");}Self::Scope{scope,local,roster}},
            3=>Self::Head(match read::<1>(input)?[0]{0=>None,1=>Some(BodyHead::decode(&read::<144>(input)?)?),_=>return Err("owned body reply head")}),
            4=>Self::OpenHead{token:token(read(input)?)?,head:BodyHead::decode(&read::<144>(input)?)?},
            5=>Self::OpenChild{token:token(read(input)?)?,object:BodyObjectRef::decode(&read::<216>(input)?)?},
            6=>Self::Demand(match read::<1>(input)?[0]{0=>None,kind@1..=3=>{let t=token(read(input)?)?;let s=match kind{1=>DemandSelector::Head(BodyHead::decode(&read::<144>(input)?)?),2=>DemandSelector::Child(BodyObjectRef::decode(&read::<216>(input)?)?),3=>DemandSelector::ChildByKey(ChildSelector::decode(&read::<176>(input)?)?),_=>unreachable!()};Some((t,s))},_=>return Err("owned body reply demand")}),
            7=>{let t=token(read(input)?)?;let offset=u64::from_be_bytes(read(input)?);let length=u32::from_be_bytes(read(input)?);if !chunk_valid(t,offset,length){return Err("owned body reply chunk");}Self::Chunk{token:t,offset,length}},
            8=>Self::RangeDone{token:token(read(input)?)?,next:u64::from_be_bytes(read(input)?)},
            9=>{let t=token(read(input)?)?;let receipt=match read::<1>(input)?[0]{1=>TerminalReceipt::Head(BodyReceipt::decode(&read::<208>(input)?)?),2=>TerminalReceipt::Child(ChildReceipt::decode(&read::<280>(input)?)?),3=>TerminalReceipt::CompleteFeed(BodyReceipt::decode(&read::<208>(input)?)?),_=>return Err("owned terminal receipt kind")};Self::TerminalReceipt{token:t,receipt}},
            _=>return Err("owned body reply tag")
        })
    }
    /// Non-payload reply emits one bounded header. Do not buffer/read ahead
    /// across a later SCM_RIGHTS marker on the original typed local socket.
    pub fn write(&self,output:&mut impl Write)->Result<(),&'static str>{
        if matches!(self,Self::Chunk{..}){return Err("owned body reply chunk");}
        self.write_header(output)
    }
    fn write_header(&self,output:&mut impl Write)->Result<(),&'static str>{
        let mut b=[0u8;234];
        let len=match self{
            Self::Status(s)=>{b[..2].copy_from_slice(&[1,*s as u8]);2},
            Self::Scope{scope,local,roster}=>{
                if !scope_valid(*scope,*local,roster){return Err("owned body reply roster");}
                // Existing roster is infrequent; allocate exact required
                // length rather than zeroing an 8KiB stack on every chunk.
                let mut row=Vec::with_capacity(99+32*roster.len());row.push(2);
                row.extend_from_slice(&scope.account);row.extend_from_slice(&scope.resource_incarnation);
                row.extend_from_slice(local);row.extend_from_slice(&(roster.len() as u16).to_be_bytes());
                for id in roster{row.extend_from_slice(id);}return write(output,&row);
            },
            Self::Head(None)=>{b[..2].copy_from_slice(&[3,0]);2},
            Self::Head(Some(h))=>{if !h.valid(){return Err("owned body reply head");}b[..2].copy_from_slice(&[3,1]);b[2..146].copy_from_slice(&h.canonical());146},
            Self::OpenHead{token:t,head}=>{token(*t)?;if !head.valid(){return Err("owned body reply head");}b[0]=4;b[1..17].copy_from_slice(t);b[17..161].copy_from_slice(&head.canonical());161},
            Self::OpenChild{token:t,object}=>{token(*t)?;if !object.valid(){return Err("owned body reply child");}b[0]=5;b[1..17].copy_from_slice(t);b[17..233].copy_from_slice(&object.canonical());233},
            Self::Demand(None)=>{b[..2].copy_from_slice(&[6,0]);2},
            Self::Demand(Some((t,s)))=>{token(*t)?;b[0]=6;b[2..18].copy_from_slice(t);match s{
                DemandSelector::Head(h)=>{if !h.valid(){return Err("owned body reply demand");}b[1]=1;b[18..162].copy_from_slice(&h.canonical());162},
                DemandSelector::Child(c)=>{if !c.valid(){return Err("owned body reply demand");}b[1]=2;b[18..234].copy_from_slice(&c.canonical());234},
                DemandSelector::ChildByKey(c)=>{if !c.valid(){return Err("owned body reply demand");}b[1]=3;b[18..194].copy_from_slice(&c.canonical());194}}},
            Self::Chunk{token:t,offset,length}=>{if !chunk_valid(*t,*offset,*length){return Err("owned body reply chunk");}b[0]=7;b[1..17].copy_from_slice(t);b[17..25].copy_from_slice(&offset.to_be_bytes());b[25..29].copy_from_slice(&length.to_be_bytes());29},
            Self::RangeDone{token:t,next}=>{token(*t)?;b[0]=8;b[1..17].copy_from_slice(t);b[17..25].copy_from_slice(&next.to_be_bytes());25},
            Self::TerminalReceipt{token:t,receipt}=>{token(*t)?;if !receipt.valid(){return Err("owned terminal receipt")}let mut row=[0u8;298];row[0]=9;row[1..17].copy_from_slice(t);let n=match receipt{TerminalReceipt::Head(r)=>{row[17]=1;row[18..226].copy_from_slice(&r.canonical());226},TerminalReceipt::Child(r)=>{row[17]=2;row[18..298].copy_from_slice(&r.canonical());298},TerminalReceipt::CompleteFeed(r)=>{row[17]=3;row[18..226].copy_from_slice(&r.canonical());226}};return write(output,&row[..n]);},
        };
        write(output,&b[..len])
    }
    pub fn read_payload<'a>(&self,input:&mut impl Read,buf:&'a mut [u8])->Result<&'a [u8],&'static str>{
        let Self::Chunk{token:t,offset,length}=self else{return Err("owned body reply chunk");};
        if !chunk_valid(*t,*offset,*length){return Err("owned body reply chunk");}
        let b=buf.get_mut(..*length as usize).ok_or("owned body reply buffer")?;
        input.read_exact(b).map_err(|_|"owned body reply closed")?;Ok(b)
    }
    pub fn write_chunk(output:&mut impl Write,t:Token,offset:u64,bytes:&[u8])->Result<(),&'static str>{
        let length=u32::try_from(bytes.len()).map_err(|_|"owned body reply chunk")?;
        Self::Chunk{token:t,offset,length}.write_header(output)?;write(output,bytes)
    }
}
#[cfg(test)]mod tests{
    use super::*;
    #[test]fn fixed_reply_exact_roster_demand_and_bounded_payload(){
        let scope=BodyScope{account:[1;32],resource_incarnation:[2;32]};let local=[3;32];
        let h=BodyHead{scope,writer:local,revision:1,digest:[4;32],length:249};
        let c=BodyObjectRef{catalog:h,child_key:[5;32],digest:[6;32],length:48*1024*1024};let t=[7;16];
        let mut bytes=Vec::new();let rows=[Reply::Status(ReplyStatus::RecoveredDurable),Reply::Scope{scope,local,roster:vec![local,[8;32]]},Reply::Head(None),Reply::Head(Some(h)),Reply::OpenHead{token:t,head:h},Reply::OpenChild{token:t,object:c},Reply::Demand(None),Reply::Demand(Some((t,DemandSelector::ChildByKey(ChildSelector{catalog:h,child_key:c.child_key}))))];
        for r in &rows{r.write(&mut bytes).unwrap();}Reply::write_chunk(&mut bytes,t,9,b"opaque").unwrap();Reply::RangeDone{token:t,next:15}.write(&mut bytes).unwrap();
        let mut input=bytes.as_slice();for r in rows{assert_eq!(Reply::read(&mut input),Ok(r));}let chunk=Reply::read(&mut input).unwrap();
        let mut buf=[0;64];assert_eq!(chunk.read_payload(&mut input,&mut buf).unwrap(),b"opaque");assert_eq!(Reply::read(&mut input),Ok(Reply::RangeDone{token:t,next:15}));assert!(input.is_empty());
        for r in [Reply::Scope{scope,local,roster:vec![local,local]},Reply::Scope{scope,local,roster:vec![[8;32]]},Reply::Chunk{token:t,offset:u64::MAX,length:1},Reply::Chunk{token:t,offset:0,length:MAX_BODY_CHUNK+1}]{
            let mut b=Vec::new();assert!(r.write_header(&mut b).is_err());assert!(b.is_empty());}
        let mut b=Vec::new();assert!(Reply::Chunk{token:t,offset:0,length:1}.write(&mut b).is_err());assert!(b.is_empty());assert!(Reply::read(&mut &[6,4][..]).is_err());assert!(Reply::read(&mut &[1,0][..]).is_err());
    }
}

/// One exact local range result. Complete proves only that requested bytes
/// arrived; the app must verify its full opaque body and commit it durably
/// before emitting a distinct authenticated import receipt.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum RangeOutcome {Complete,Unavailable(ReplyStatus)}

/// Decode one already-admitted Read/ReadChild reply sequence with no retained
/// payload copy. The original caller owns the exact token, range, destination
/// transaction, and reusable bounded buffer. Any partial error leaves the
/// caller's transaction unaccepted and the original stream non-reusable.
/// A terminal RangeDone is consumed but never presumed to be a body ACK.
pub fn read_range(input:&mut impl Read,expected_token:Token,offset:u64,length:u32,
    buffer:&mut[u8],mut receive:impl FnMut(&[u8])->Result<(),&'static str>)->Result<RangeOutcome,&'static str>{
    if !chunk_valid(expected_token,offset,length)||buffer.len()<length as usize{return Err("owned body range");}
    let end=offset.checked_add(u64::from(length)).ok_or("owned body range")?;
    let mut next=offset;
    loop{
        let reply=Reply::read(input)?;
        match reply{
            Reply::Chunk{token,offset,length}=>{
                if token!=expected_token||offset!=next||next.checked_add(u64::from(length)).is_none_or(|n|n>end){return Err("owned body range chunk");}
                receive(reply.read_payload(input,buffer)?)?;
                next+=u64::from(length);
            }
            Reply::RangeDone{token,next:terminal} if token==expected_token&&terminal==end&&next==end=>return Ok(RangeOutcome::Complete),
            Reply::Status(status @ (ReplyStatus::Deferred|ReplyStatus::Denied|ReplyStatus::Stale)) if next==offset=>return Ok(RangeOutcome::Unavailable(status)),
            _=>return Err("owned body range terminal"),
        }
    }
}

#[cfg(test)]mod range_tests{
    use super::*;
    const T:Token=[5;16];
    fn chunk(out:&mut Vec<u8>,token:Token,offset:u64,data:&[u8]){Reply::write_chunk(out,token,offset,data).unwrap();}
    fn done(out:&mut Vec<u8>,token:Token,next:u64){Reply::RangeDone{token,next}.write(out).unwrap();}
    #[test]fn exact_contiguous_range_sequences_use_one_buffer_and_leave_next_header(){
        let mut rows=Vec::new();chunk(&mut rows,T,11,b"abc");chunk(&mut rows,T,14,b"defg");done(&mut rows,T,18);Reply::Head(None).write(&mut rows).unwrap();
        let mut input=rows.as_slice();let mut buffer=[0;7];let mut got=Vec::new();
        assert_eq!(read_range(&mut input,T,11,7,&mut buffer,|bytes|{got.extend_from_slice(bytes);Ok(())}),Ok(RangeOutcome::Complete));
        assert_eq!(got,b"abcdefg");assert_eq!(Reply::read(&mut input),Ok(Reply::Head(None)));assert!(input.is_empty());
        let data=vec![0x13;MAX_BODY_CHUNK as usize];let mut rows=Vec::new();chunk(&mut rows,T,0,&data);done(&mut rows,T,data.len() as u64);
        let mut buffer=vec![0;MAX_BODY_CHUNK as usize];let mut count=0;let mut input=rows.as_slice();
        assert_eq!(read_range(&mut input,T,0,MAX_BODY_CHUNK,&mut buffer,|bytes|{assert_eq!(bytes,data);count+=1;Ok(())}),Ok(RangeOutcome::Complete));assert_eq!(count,1);
    }
    #[test]fn malformed_offset_token_boundary_status_and_sink_never_complete(){
        let bad=|rows:Vec<u8>|{let mut input=rows.as_slice();let mut buf=[0;7];assert!(read_range(&mut input,T,11,7,&mut buf,|_|Ok(())).is_err());};
        let mut rows=Vec::new();done(&mut rows,T,18);bad(rows);
        let mut rows=Vec::new();chunk(&mut rows,[6;16],11,b"abcdefg");done(&mut rows,T,18);bad(rows);
        let mut rows=Vec::new();chunk(&mut rows,T,12,b"abcdef");done(&mut rows,T,18);bad(rows);
        let mut rows=Vec::new();chunk(&mut rows,T,11,b"abcdefgh");done(&mut rows,T,19);bad(rows);
        let mut rows=Vec::new();chunk(&mut rows,T,11,b"abc");chunk(&mut rows,T,13,b"defg");done(&mut rows,T,18);bad(rows);
        let mut rows=Vec::new();chunk(&mut rows,T,11,b"abcdefg");done(&mut rows,[6;16],18);bad(rows);
        let mut rows=Vec::new();chunk(&mut rows,T,11,b"abcdefg");done(&mut rows,T,17);bad(rows);
        let mut rows=Vec::new();chunk(&mut rows,T,11,b"abc");Reply::Status(ReplyStatus::Deferred).write(&mut rows).unwrap();bad(rows);
        let mut rows=Vec::new();chunk(&mut rows,T,11,b"abcdefg");rows.pop();bad(rows);
        let mut rows=Vec::new();Reply::Status(ReplyStatus::Applied).write(&mut rows).unwrap();bad(rows);
        let mut rows=Vec::new();Reply::Status(ReplyStatus::Deferred).write(&mut rows).unwrap();let mut buf=[0;7];
        assert_eq!(read_range(&mut rows.as_slice(),T,11,7,&mut buf,|_|panic!("no bytes")),Ok(RangeOutcome::Unavailable(ReplyStatus::Deferred)));
        let mut rows=Vec::new();chunk(&mut rows,T,11,b"abcdefg");done(&mut rows,T,18);
        assert!(read_range(&mut rows.as_slice(),T,11,7,&mut buf,|_|Err("sink failed")).is_err());
        assert!(read_range(&mut rows.as_slice(),T,u64::MAX,7,&mut buf,|_|Ok(())).is_err());
        assert!(read_range(&mut rows.as_slice(),T,11,7,&mut [0;6],|_|Ok(())).is_err());
    }
}

#[cfg(test)]mod terminal_receipt_tests{
    use super::*;use crate::owned_body_local::LocalCommand;
    #[test]fn exact_source_receipt_relay_and_confirmation_framing(){
        let scope=BodyScope{account:[1;32],resource_incarnation:[2;32]};
        let head=BodyHead{scope,writer:[3;32],revision:7,digest:[4;32],length:249};
        let child=BodyObjectRef{catalog:head,child_key:[5;32],digest:[6;32],length:173};
        let h=BodyReceipt{head,recipient:[7;32],durable_import:[8;32]};
        let c=ChildReceipt{object:child,recipient:[7;32],durable_import:[8;32]};
        let t=[9;16];
        let mut digests=Vec::new();
        for (receipt,kind,len) in [(TerminalReceipt::Head(h),1,226),(TerminalReceipt::Child(c),2,298),(TerminalReceipt::CompleteFeed(h),3,226)]{
            assert!(receipt.valid());assert_eq!(receipt.catalog(),head);assert_eq!(receipt.recipient(),[7;32]);
            let digest=receipt.confirmation_digest().unwrap();digests.push(digest);
            let notice=Reply::TerminalReceipt{token:t,receipt};let mut bytes=Vec::new();
            notice.write(&mut bytes).unwrap();assert_eq!(bytes.len(),len);assert_eq!(bytes[0],9);assert_eq!(bytes[17],kind);
            for n in 0..bytes.len(){assert!(Reply::read(&mut &bytes[..n]).is_err());}
            let mut bad=bytes.clone();bad[17]=0;assert!(Reply::read(&mut bad.as_slice()).is_err());
            let mut bad=bytes.clone();bad[1..17].fill(0);assert!(Reply::read(&mut bad.as_slice()).is_err());
            let mut bad=bytes.clone();bad[len-32..].fill(0);assert!(Reply::read(&mut bad.as_slice()).is_err());
            Reply::Demand(None).write(&mut bytes).unwrap();let mut input=bytes.as_slice();
            assert_eq!(Reply::read(&mut input),Ok(notice));assert_eq!(Reply::read(&mut input),Ok(Reply::Demand(None)));assert!(input.is_empty());
            let confirm=LocalCommand::ConfirmReceipt(t,digest);let mut wire=Vec::new();confirm.write(&mut wire).unwrap();
            assert_eq!(wire.len(),49);assert_eq!(wire[0],14);
            for n in 0..wire.len(){assert!(LocalCommand::read(&mut &wire[..n]).is_err());}
            let mut bad=wire.clone();bad[1..17].fill(0);assert!(LocalCommand::read(&mut bad.as_slice()).is_err());
            let mut bad=wire.clone();bad[17..].fill(0);assert!(LocalCommand::read(&mut bad.as_slice()).is_err());
            LocalCommand::NextDemand.write(&mut wire).unwrap();let mut input=wire.as_slice();
            assert_eq!(LocalCommand::read(&mut input),Ok(confirm));assert_eq!(LocalCommand::read(&mut input),Ok(LocalCommand::NextDemand));assert!(input.is_empty());
        }
        assert_ne!(digests[0],digests[1]);
        assert_ne!(digests[0],digests[2]);assert_ne!(digests[1],digests[2]);
        assert!(TerminalReceipt::CompleteFeed(BodyReceipt{durable_import:[0;32],..h}).confirmation_digest().is_err());
        assert_ne!(digests[0],TerminalReceipt::Head(BodyReceipt{recipient:[11;32],..h}).confirmation_digest().unwrap());
        assert_ne!(digests[0],TerminalReceipt::Head(BodyReceipt{durable_import:[12;32],..h}).confirmation_digest().unwrap());
        assert_ne!(digests[1],TerminalReceipt::Child(ChildReceipt{object:BodyObjectRef{child_key:[13;32],..child},..c}).confirmation_digest().unwrap());
        assert!(TerminalReceipt::Head(BodyReceipt{durable_import:[0;32],..h}).confirmation_digest().is_err());
        assert!(Reply::TerminalReceipt{token:[0;16],receipt:TerminalReceipt::Head(h)}.write(&mut Vec::new()).is_err());
        assert!(LocalCommand::ConfirmReceipt(t,[0;32]).write(&mut Vec::new()).is_err());
    }
}
