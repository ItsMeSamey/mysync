//! Canonical app-owned opaque resource metadata only. Decoding is structural, not authorization.
//! Transport must derive owner, roster, scope and generation from authenticated platform context.
use sha2::{Digest, Sha256};
pub type Id = [u8;32];
fn nonzero(id:&Id)->bool{*id != [0;32]}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct BodyScope { pub account:Id, pub resource_incarnation:Id }
impl BodyScope { pub fn valid(&self)->bool{nonzero(&self.account)&&nonzero(&self.resource_incarnation)} }

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct BodyHead {
    pub scope:BodyScope, pub writer:Id, pub revision:u64, pub digest:Id, pub length:u64
}
impl BodyHead {
    pub fn valid(&self)->bool {
        self.scope.valid()&&nonzero(&self.writer)&&self.revision>0&&nonzero(&self.digest)&&self.length>0
    }
    // Canonical 144 bytes, network byte order, no serialization-dependent identity.
    pub fn canonical(&self)->[u8;144] {
        let mut out=[0;144];
        out[..32].copy_from_slice(&self.scope.account);
        out[32..64].copy_from_slice(&self.scope.resource_incarnation);
        out[64..96].copy_from_slice(&self.writer);
        out[96..104].copy_from_slice(&self.revision.to_be_bytes());
        out[104..136].copy_from_slice(&self.digest);
        out[136..].copy_from_slice(&self.length.to_be_bytes());out
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct BodyRead { pub head:BodyHead,pub offset:u64,pub length:u32 }
impl BodyRead {
    pub fn canonical(&self)->[u8;156] {
        let mut out=[0;156];out[..144].copy_from_slice(&self.head.canonical());
        out[144..152].copy_from_slice(&self.offset.to_be_bytes());
        out[152..].copy_from_slice(&self.length.to_be_bytes());out
    }
    pub fn valid(&self,max_existing_frame:u32)->bool {
        self.head.valid()&&self.length>0&&self.length<=max_existing_frame&&
        self.offset.checked_add(u64::from(self.length)).is_some_and(|end|end<=self.head.length)
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct BodyReceipt { pub head:BodyHead,pub recipient:Id,pub durable_import:Id }
impl BodyReceipt {
    pub fn canonical(&self)->[u8;208] {
        let mut out=[0;208];out[..144].copy_from_slice(&self.head.canonical());
        out[144..176].copy_from_slice(&self.recipient);out[176..].copy_from_slice(&self.durable_import);out
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct LegacyFence {
    pub scope:BodyScope,pub source_replica:Id,pub source_core:Id,pub generation:Id,
    pub upper_exclusive:u64,pub expected_chain:Id
}
impl LegacyFence {
    pub fn canonical(&self)->[u8;200] {
        let mut out=[0;200];out[..32].copy_from_slice(&self.scope.account);
        out[32..64].copy_from_slice(&self.scope.resource_incarnation);
        out[64..96].copy_from_slice(&self.source_replica);
        out[96..128].copy_from_slice(&self.source_core);
        out[128..160].copy_from_slice(&self.generation);
        out[160..168].copy_from_slice(&self.upper_exclusive.to_be_bytes());
        out[168..].copy_from_slice(&self.expected_chain);out
    }
    pub fn initial_chain(&self)->Id {
        let mut h=Sha256::new();h.update(b"MySync app-owned legacy migration chain v1\0");
        h.update(self.scope.account);h.update(self.scope.resource_incarnation);
        h.update(self.source_replica);h.update(self.source_core);h.update(self.generation);
        h.update(self.upper_exclusive.to_be_bytes());h.finalize().into()
    }
    pub fn valid(&self)->bool{self.scope.valid()&&nonzero(&self.source_replica)&&nonzero(&self.source_core)&&
        nonzero(&self.generation)&&nonzero(&self.expected_chain)}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct LegacyRow {
    pub index:u64,pub slot_writer:Id,pub revision_writer:Id,pub revision:u64,
    pub mutation_id:Id,pub raw_record_digest:Id,pub digest:Id,pub length:u64,pub present:bool
}
impl LegacyRow {
    pub fn canonical(&self)->[u8;185] {
        let mut out=[0;185];out[..8].copy_from_slice(&self.index.to_be_bytes());
        out[8..40].copy_from_slice(&self.slot_writer);
        out[40..72].copy_from_slice(&self.revision_writer);
        out[72..80].copy_from_slice(&self.revision.to_be_bytes());
        out[80..112].copy_from_slice(&self.mutation_id);
        out[112..144].copy_from_slice(&self.raw_record_digest);
        out[144]=u8::from(self.present);out[145..177].copy_from_slice(&self.digest);
        out[177..].copy_from_slice(&self.length.to_be_bytes());out
    }
    // First typed MyPass legacy adapter must decode exact canonical slot
    // writer from the raw key, compare it to Revision.writer, and bind both
    // exact mutation id and raw physical block hash. Unknown/malformed holds.
    pub fn valid(&self)->bool {
        nonzero(&self.slot_writer)&&self.slot_writer==self.revision_writer&&self.revision>0&&
        nonzero(&self.mutation_id)&&nonzero(&self.raw_record_digest)&&
        if self.present {nonzero(&self.digest)&&self.length>0} else {self.digest==[0;32]&&self.length==0}
    }
    pub fn advance(&self,fence:&LegacyFence,prior:Id)->Result<Id,&'static str>{
        if !self.valid()||self.index>=fence.upper_exclusive{return Err("legacy-row");}
        let mut h=Sha256::new();h.update(b"MySync app-owned legacy row v1\0");
        h.update(fence.scope.account);h.update(fence.scope.resource_incarnation);
        h.update(fence.source_replica);h.update(fence.source_core);h.update(fence.generation);h.update(prior);
        h.update(self.canonical());
        Ok(h.finalize().into())
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct LegacyAck {
    pub fence:LegacyFence,pub row:LegacyRow,pub recipient:Id,
    pub durable_import:Id,pub next_chain:Id
}
impl LegacyAck {
    pub fn canonical(&self)->[u8;481] {
        let mut out=[0;481];out[..200].copy_from_slice(&self.fence.canonical());
        out[200..385].copy_from_slice(&self.row.canonical());
        out[385..417].copy_from_slice(&self.recipient);
        out[417..449].copy_from_slice(&self.durable_import);
        out[449..].copy_from_slice(&self.next_chain);out
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct LegacyFinalReceipt {
    pub fence:LegacyFence,pub recipient:Id,pub durable_union:Id,pub successor:BodyHead
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct LegacyCoverageReceipt {
    pub scope:BodyScope,pub recipient:Id,pub coverage_digest:Id,
    pub durable_union:Id,pub successor:BodyHead
}
impl LegacyCoverageReceipt {
    pub fn canonical(&self)->[u8;304] {
        let mut out=[0;304];out[..32].copy_from_slice(&self.scope.account);
        out[32..64].copy_from_slice(&self.scope.resource_incarnation);
        out[64..96].copy_from_slice(&self.recipient);
        out[96..128].copy_from_slice(&self.coverage_digest);
        out[128..160].copy_from_slice(&self.durable_union);
        out[160..].copy_from_slice(&self.successor.canonical());out
    }
}
pub fn coverage_digest(scope:BodyScope,recipient:Id,required:&[LegacyFence])->Result<Id,&'static str>{
    if !scope.valid()||!nonzero(&recipient)||required.is_empty(){return Err("legacy-coverage");}
    let mut ordered=required.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|f|(f.source_replica,f.source_core));
    let mut h=Sha256::new();h.update(b"MySync app-owned legacy coverage v1\0");
    h.update(scope.account);h.update(scope.resource_incarnation);h.update(recipient);
    h.update(u64::try_from(ordered.len()).map_err(|_|"legacy-coverage")?.to_be_bytes());
    let mut previous=None;
    for fence in ordered {
        let identity=(fence.source_replica,fence.source_core);
        if !fence.valid()||fence.scope!=scope||previous==Some(identity){return Err("legacy-coverage");}
        previous=Some(identity);h.update(fence.canonical());
    }
    Ok(h.finalize().into())
}


fn fixed<const N:usize>(raw:&[u8])->Result<&[u8;N],&'static str>{raw.try_into().map_err(|_|"owned-body-width")}
fn bytes<const N:usize>(raw:&[u8])->Result<[u8;N],&'static str>{Ok(*fixed(raw)?)}
fn u64be(raw:&[u8])->Result<u64,&'static str>{Ok(u64::from_be_bytes(bytes(raw)?))}
fn u32be(raw:&[u8])->Result<u32,&'static str>{Ok(u32::from_be_bytes(bytes(raw)?))}
impl BodyScope {
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<64>(raw)?;
        let value=Self{account:bytes(&x[..32])?,resource_incarnation:bytes(&x[32..])?};
        if !value.valid(){return Err("body-owner");}Ok(value)}
}
impl BodyHead {
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<144>(raw)?;
        let value=Self{scope:BodyScope::decode(&x[..64])?,writer:bytes(&x[64..96])?,revision:u64be(&x[96..104])?,digest:bytes(&x[104..136])?,length:u64be(&x[136..])?};
        if !value.valid(){return Err("body-head");}Ok(value)}
}
impl BodyRead {
    pub fn decode(raw:&[u8],max_existing_frame:u32)->Result<Self,&'static str>{let x=fixed::<156>(raw)?;
        let value=Self{head:BodyHead::decode(&x[..144])?,offset:u64be(&x[144..152])?,length:u32be(&x[152..])?};
        if !value.valid(max_existing_frame){return Err("body-range");}Ok(value)}
}
impl BodyReceipt {
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<208>(raw)?;
        let value=Self{head:BodyHead::decode(&x[..144])?,recipient:bytes(&x[144..176])?,durable_import:bytes(&x[176..])?};
        if !nonzero(&value.recipient)||!nonzero(&value.durable_import){return Err("body-receipt");}Ok(value)}
}
impl LegacyFence {
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<200>(raw)?;
        let value=Self{scope:BodyScope::decode(&x[..64])?,source_replica:bytes(&x[64..96])?,source_core:bytes(&x[96..128])?,generation:bytes(&x[128..160])?,upper_exclusive:u64be(&x[160..168])?,expected_chain:bytes(&x[168..])?};
        if !value.valid(){return Err("legacy-fence");}Ok(value)}
}
impl LegacyRow {
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<185>(raw)?;
        let present=match x[144]{0=>false,1=>true,_=>return Err("legacy-row")};
        let value=Self{index:u64be(&x[..8])?,slot_writer:bytes(&x[8..40])?,revision_writer:bytes(&x[40..72])?,revision:u64be(&x[72..80])?,mutation_id:bytes(&x[80..112])?,raw_record_digest:bytes(&x[112..144])?,present,digest:bytes(&x[145..177])?,length:u64be(&x[177..])?};
        if !value.valid(){return Err("legacy-row");}Ok(value)}
}
impl LegacyAck {
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<481>(raw)?;
        let value=Self{fence:LegacyFence::decode(&x[..200])?,row:LegacyRow::decode(&x[200..385])?,recipient:bytes(&x[385..417])?,durable_import:bytes(&x[417..449])?,next_chain:bytes(&x[449..])?};
        if value.row.index>=value.fence.upper_exclusive||!nonzero(&value.recipient)||!nonzero(&value.durable_import)||!nonzero(&value.next_chain){return Err("legacy-ack");}Ok(value)}
}
impl LegacyFinalReceipt {
    pub fn canonical(&self)->[u8;408]{let mut out=[0;408];out[..200].copy_from_slice(&self.fence.canonical());out[200..232].copy_from_slice(&self.recipient);out[232..264].copy_from_slice(&self.durable_union);out[264..].copy_from_slice(&self.successor.canonical());out}
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<408>(raw)?;
        let value=Self{fence:LegacyFence::decode(&x[..200])?,recipient:bytes(&x[200..232])?,durable_union:bytes(&x[232..264])?,successor:BodyHead::decode(&x[264..])?};
        if value.successor.scope!=value.fence.scope||value.successor.writer!=value.recipient||!nonzero(&value.durable_union){return Err("legacy-final");}Ok(value)}
}
impl LegacyCoverageReceipt {
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<304>(raw)?;
        let value=Self{scope:BodyScope::decode(&x[..64])?,recipient:bytes(&x[64..96])?,coverage_digest:bytes(&x[96..128])?,durable_union:bytes(&x[128..160])?,successor:BodyHead::decode(&x[160..])?};
        if value.successor.scope!=value.scope||value.successor.writer!=value.recipient||!nonzero(&value.coverage_digest)||!nonzero(&value.durable_union){return Err("legacy-coverage");}Ok(value)}
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hex(bytes:impl AsRef<[u8]>)->String{bytes.as_ref().iter().map(|v|format!("{v:02x}")).collect()}
    #[test] fn strict_width_ranges_owner_and_canonical_vectors(){
        let scope=BodyScope{account:[1;32],resource_incarnation:[2;32]};
        let head=BodyHead{scope,writer:[3;32],revision:1,digest:[4;32],length:20*1024*1024+64};
        assert_eq!(BodyHead::decode(&head.canonical()),Ok(head));
        let mut too_long=head.canonical().to_vec();too_long.push(0);assert!(BodyHead::decode(&too_long).is_err());
        let mut bad=head.canonical();bad[96..104].fill(0);assert!(BodyHead::decode(&bad).is_err());
        let request=BodyRead{head,offset:head.length-64,length:64};
        assert_eq!(BodyRead::decode(&request.canonical(),65536),Ok(request));
        assert!(BodyRead::decode(&request.canonical(),63).is_err());
        assert!(BodyRead::decode(&BodyRead{offset:u64::MAX,..request}.canonical(),65536).is_err());
        let receipt=BodyReceipt{head,recipient:[5;32],durable_import:[8;32]};
        assert_eq!(BodyReceipt::decode(&receipt.canonical()),Ok(receipt));
        assert!(BodyReceipt::decode(&BodyReceipt{durable_import:[0;32],..receipt}.canonical()).is_err());
        let first=LegacyRow{index:0,slot_writer:[7;32],revision_writer:[7;32],revision:1,
            mutation_id:[10;32],raw_record_digest:[11;32],digest:[4;32],length:9,present:true};
        let second=LegacyRow{index:1,slot_writer:[3;32],revision_writer:[3;32],revision:2,
            mutation_id:[12;32],raw_record_digest:[13;32],digest:[0;32],length:0,present:false};
        let mut fence=LegacyFence{scope,source_replica:[3;32],source_core:[14;32],generation:[9;32],upper_exclusive:2,expected_chain:[0;32]};
        let a=first.advance(&fence,fence.initial_chain()).unwrap();let b=second.advance(&fence,a).unwrap();fence.expected_chain=b;
        let ack=LegacyAck{fence,row:first,recipient:[5;32],durable_import:[8;32],next_chain:a};
        assert_eq!(hex(Sha256::digest(fence.canonical())),"3c230db8dba4dea9b763544e6f0ca1908d123d867e683476786d9ca1fd670634");
        assert_eq!(hex(Sha256::digest(first.canonical())),"122277b28d04b8f021625992918d0f1fed24f75c8d5aa6011a8db939b87b1e81");
        assert_eq!(hex(Sha256::digest(ack.canonical())),"440fd808751ebb9f2d389377690c0ceb0988b672006f93fae5b8349371e96032");
        assert_eq!(LegacyFence::decode(&fence.canonical()),Ok(fence));assert_eq!(LegacyRow::decode(&first.canonical()),Ok(first));assert_eq!(LegacyRow::decode(&second.canonical()),Ok(second));assert_eq!(LegacyAck::decode(&ack.canonical()),Ok(ack));
        let mut malformed=first.canonical();malformed[144]=2;assert!(LegacyRow::decode(&malformed).is_err());
        assert!(LegacyRow::decode(&LegacyRow{digest:[4;32],..second}.canonical()).is_err());
        assert!(LegacyAck::decode(&LegacyAck{row:LegacyRow{index:2,..first},..ack}.canonical()).is_err());
        let successor=BodyHead{writer:[5;32],..head};let final_r=LegacyFinalReceipt{fence,recipient:[5;32],durable_union:[2;32],successor};
        assert_eq!(LegacyFinalReceipt::decode(&final_r.canonical()),Ok(final_r));
        let global=LegacyCoverageReceipt{scope,recipient:[5;32],coverage_digest:coverage_digest(scope,[5;32],&[fence]).unwrap(),durable_union:[2;32],successor};
        assert_eq!(hex(global.coverage_digest),"db1cb2f971cb291f4aa5567806101724cafdd37ea219053292a5de2010cda955");
        assert_eq!(LegacyCoverageReceipt::decode(&global.canonical()),Ok(global));
        assert!(LegacyCoverageReceipt::decode(&LegacyCoverageReceipt{successor:head,..global}.canonical()).is_err());
    }
}

/// Opaque app-owned immutable child of an exact current catalog head. This
/// is a request *selector*, never authentication or membership proof. The
/// original reviewed source app must resolve its own catalog membership and
/// digest/length, never a path supplied by peer. Provider retains no child row.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct BodyObjectRef{pub catalog:BodyHead,pub child_key:Id,pub digest:Id,pub length:u64}
impl BodyObjectRef{
    pub fn valid(&self)->bool{self.catalog.valid()&&nonzero(&self.child_key)&&nonzero(&self.digest)&&self.length>0}
    pub fn canonical(&self)->[u8;216]{let mut out=[0;216];out[..144].copy_from_slice(&self.catalog.canonical());out[144..176].copy_from_slice(&self.child_key);out[176..208].copy_from_slice(&self.digest);out[208..].copy_from_slice(&self.length.to_be_bytes());out}
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<216>(raw)?;let value=Self{catalog:BodyHead::decode(&x[..144])?,child_key:bytes(&x[144..176])?,digest:bytes(&x[176..208])?,length:u64be(&x[208..])?};if !value.valid(){return Err("body-object");}Ok(value)}
}
/// Resolve app-defined child key under one exact current opaque catalog.
/// No digest/length is guessed by receiver, no membership inferred by
/// provider; actual authenticated source app returns the immutable object
/// and captured descriptor on the same admitted volatile token.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ChildSelector{pub catalog:BodyHead,pub child_key:Id}
impl ChildSelector{
    pub fn valid(&self)->bool{self.catalog.valid()&&nonzero(&self.child_key)}
    pub fn canonical(&self)->[u8;176]{let mut out=[0;176];out[..144].copy_from_slice(&self.catalog.canonical());out[144..].copy_from_slice(&self.child_key);out}
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<176>(raw)?;let value=Self{catalog:BodyHead::decode(&x[..144])?,child_key:bytes(&x[144..])?};if !value.valid(){return Err("body-child-selector");}Ok(value)}
    // Structural response binding only. Actual source/recipient generation,
    // catalog membership, exact FD digest/length and lease checks external.
    pub fn matches(&self,object:BodyObjectRef)->bool{self.valid()&&object.valid()&&object.catalog==self.catalog&&object.child_key==self.child_key}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub struct ChildRead{pub object:BodyObjectRef,pub offset:u64,pub length:u32}
impl ChildRead{
    pub fn valid(&self,max_frame:u32)->bool{self.object.valid()&&self.length>0&&self.length<=max_frame&&self.offset.checked_add(u64::from(self.length)).is_some_and(|end|end<=self.object.length)}
    pub fn canonical(&self)->[u8;228]{let mut out=[0;228];out[..216].copy_from_slice(&self.object.canonical());out[216..224].copy_from_slice(&self.offset.to_be_bytes());out[224..].copy_from_slice(&self.length.to_be_bytes());out}
    pub fn decode(raw:&[u8],max_frame:u32)->Result<Self,&'static str>{let x=fixed::<228>(raw)?;let value=Self{object:BodyObjectRef::decode(&x[..216])?,offset:u64be(&x[216..224])?,length:u32be(&x[224..])?};if !value.valid(max_frame){return Err("body-object-range");}Ok(value)}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub struct ChildReceipt{pub object:BodyObjectRef,pub recipient:Id,pub durable_import:Id}
impl ChildReceipt{
    pub fn canonical(&self)->[u8;280]{let mut out=[0;280];out[..216].copy_from_slice(&self.object.canonical());out[216..248].copy_from_slice(&self.recipient);out[248..].copy_from_slice(&self.durable_import);out}
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<280>(raw)?;let value=Self{object:BodyObjectRef::decode(&x[..216])?,recipient:bytes(&x[216..248])?,durable_import:bytes(&x[248..])?};if !nonzero(&value.recipient)||!nonzero(&value.durable_import){return Err("body-object-receipt");}Ok(value)}
}
#[cfg(test)]mod child_tests{
use super::*;
#[test]fn child_large_opaque_membership_key_strict_range_and_receipt(){
 let catalog=BodyHead{scope:BodyScope{account:[1;32],resource_incarnation:[2;32]},writer:[3;32],revision:1,digest:[4;32],length:95};
 let object=BodyObjectRef{catalog,child_key:[5;32],digest:[6;32],length:48*1024*1024+17};assert_eq!(BodyObjectRef::decode(&object.canonical()),Ok(object));
 let selector=ChildSelector{catalog,child_key:object.child_key};assert_eq!(ChildSelector::decode(&selector.canonical()),Ok(selector));assert!(selector.matches(object));assert!(!selector.matches(BodyObjectRef{child_key:[7;32],..object}));assert!(!selector.matches(BodyObjectRef{catalog:BodyHead{revision:2,..catalog},..object}));assert!(ChildSelector::decode(&ChildSelector{child_key:[0;32],..selector}.canonical()).is_err());assert!(ChildSelector::decode(&selector.canonical()[..175]).is_err());
 let r=ChildRead{object,offset:object.length-17,length:17};assert_eq!(ChildRead::decode(&r.canonical(),65536),Ok(r));assert!(ChildRead::decode(&ChildRead{offset:u64::MAX,..r}.canonical(),65536).is_err());
 let receipt=ChildReceipt{object,recipient:[7;32],durable_import:[8;32]};assert_eq!(ChildReceipt::decode(&receipt.canonical()),Ok(receipt));assert!(ChildReceipt::decode(&ChildReceipt{recipient:[0;32],..receipt}.canonical()).is_err());assert!(BodyObjectRef::decode(&BodyObjectRef{child_key:[0;32],..object}.canonical()).is_err());
 let mut bytes=object.canonical().to_vec();bytes.push(0);assert!(BodyObjectRef::decode(&bytes).is_err());
}
}

/// APP-SIDE operation-log metadata only; provider never parses, retains or applies
/// these records. Sensitive before/after/dependency commitments MUST remain inside
/// app authenticated encryption (or use appropriately keyed opaque commitments).
/// App-specific authenticated body defines operation semantics,
/// causal dependencies and conflict handling. Optional hashes are explicitly
/// absent/present (zero reserved), never a replacement for body authentication.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct OperationHeader {
    pub scope:BodyScope,pub writer:Id,pub sequence:u64,pub previous_chain:Id,
    pub body_digest:Id,pub body_length:u64,pub before_hash:Option<Id>,
    pub after_hash:Option<Id>,pub dependencies_digest:Option<Id>,
}
pub fn operation_genesis(scope:BodyScope,writer:Id)->Id{
    let mut h=Sha256::new();h.update(b"MySync app-owned operation chain v1\0");h.update(scope.account);h.update(scope.resource_incarnation);h.update(writer);h.finalize().into()
}
impl OperationHeader{
    pub fn valid(&self)->bool{
        self.scope.valid()&&nonzero(&self.writer)&&self.sequence>0&&nonzero(&self.previous_chain)&&nonzero(&self.body_digest)&&self.body_length>0
        &&(self.sequence!=1||self.previous_chain==operation_genesis(self.scope,self.writer))
        &&[self.before_hash,self.after_hash,self.dependencies_digest].into_iter().flatten().all(|id|nonzero(&id))
    }
    pub fn canonical(&self)->[u8;273]{let mut out=[0;273];out[..32].copy_from_slice(&self.scope.account);out[32..64].copy_from_slice(&self.scope.resource_incarnation);out[64..96].copy_from_slice(&self.writer);out[96..104].copy_from_slice(&self.sequence.to_be_bytes());out[104..136].copy_from_slice(&self.previous_chain);out[136..168].copy_from_slice(&self.body_digest);out[168..176].copy_from_slice(&self.body_length.to_be_bytes());
        for (i,v) in [self.before_hash,self.after_hash,self.dependencies_digest].into_iter().enumerate(){if let Some(id)=v{out[176]|=1<<i;out[177+32*i..209+32*i].copy_from_slice(&id);}}out}
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<273>(raw)?;let flags=x[176];if flags&!7!=0{return Err("operation-flags");}
        let field=|i:usize|->Result<Option<Id>,&'static str>{let id:Id=bytes(&x[177+32*i..209+32*i])?;if flags&(1<<i)!=0{if !nonzero(&id){return Err("operation-hash");}Ok(Some(id))}else if nonzero(&id){Err("operation-hash")}else{Ok(None)}};
        let value=Self{scope:BodyScope::decode(&x[..64])?,writer:bytes(&x[64..96])?,sequence:u64be(&x[96..104])?,previous_chain:bytes(&x[104..136])?,body_digest:bytes(&x[136..168])?,body_length:u64be(&x[168..176])?,before_hash:field(0)?,after_hash:field(1)?,dependencies_digest:field(2)?};if !value.valid(){return Err("operation-header");}Ok(value)}
    /// Caller must check exact durable prior cursor/chain and authenticate
    /// complete body + original writer, never advance on header alone.
    pub fn next_chain(&self)->Result<Id,&'static str>{if !self.valid(){return Err("operation-header");}let mut h=Sha256::new();h.update(b"MySync app-owned operation row v1\0");h.update(self.canonical());Ok(h.finalize().into())}
}
/// Compact descriptor is app-owned immutable body of outer BodyHead (not
/// provider persistent op history). Checkpoint child optional; a fresh peer
/// can request an exact checkpoint+tail, settled peers request missing ops.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub struct OperationCheckpoint{pub through:u64,pub chain:Id,pub child_key:Id,pub digest:Id,pub length:u64}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub struct OperationFeed{pub scope:BodyScope,pub writer:Id,pub checkpoint:Option<OperationCheckpoint>,pub upper:u64,pub chain:Id}
impl OperationFeed{
    pub fn valid(&self)->bool{
        if !self.scope.valid()||!nonzero(&self.writer)||!nonzero(&self.chain){return false;}
        let genesis=operation_genesis(self.scope,self.writer);let (through,chain)=match self.checkpoint{Some(c)=>{if !nonzero(&c.chain)||!nonzero(&c.child_key)||!nonzero(&c.digest)||c.length==0||(c.through==0&&c.chain!=genesis){return false;}(c.through,c.chain)},None=>(0,genesis)};
        self.upper>=through&&(self.upper!=through||self.chain==chain)
    }
    pub fn canonical(&self)->[u8;249]{let mut out=[0;249];out[..32].copy_from_slice(&self.scope.account);out[32..64].copy_from_slice(&self.scope.resource_incarnation);out[64..96].copy_from_slice(&self.writer);if let Some(c)=self.checkpoint{out[96]=1;out[97..105].copy_from_slice(&c.through.to_be_bytes());out[105..137].copy_from_slice(&c.chain);out[137..169].copy_from_slice(&c.child_key);out[169..201].copy_from_slice(&c.digest);out[201..209].copy_from_slice(&c.length.to_be_bytes());}out[209..217].copy_from_slice(&self.upper.to_be_bytes());out[217..].copy_from_slice(&self.chain);out}
    pub fn decode(raw:&[u8])->Result<Self,&'static str>{let x=fixed::<249>(raw)?;let checkpoint=match x[96]{0 if x[97..209].iter().all(|v|*v==0)=>None,1=>Some(OperationCheckpoint{through:u64be(&x[97..105])?,chain:bytes(&x[105..137])?,child_key:bytes(&x[137..169])?,digest:bytes(&x[169..201])?,length:u64be(&x[201..209])?}),_=>return Err("operation-checkpoint")};let value=Self{scope:BodyScope::decode(&x[..64])?,writer:bytes(&x[64..96])?,checkpoint,upper:u64be(&x[209..217])?,chain:bytes(&x[217..])?};if !value.valid(){return Err("operation-feed");}Ok(value)}
    /// Identity only, after app verifies exact opaque outer body digest/length
    /// and authenticates/decrypts its descriptor. Never compare plaintext
    /// descriptor hash/length to an encrypted outer body or expose secret hashes.
    pub fn matches_outer_identity(&self,head:BodyHead)->bool{self.valid()&&head.valid()&&head.scope==self.scope&&head.writer==self.writer}
}
#[cfg(test)]mod operation_tests{
use super::*;
#[test]fn exact_operation_feed_genesis_optional_hashes_checkpoint_and_replay(){
 let scope=BodyScope{account:[1;32],resource_incarnation:[2;32]};let writer=[3;32];let genesis=operation_genesis(scope,writer);
 let op=OperationHeader{scope,writer,sequence:1,previous_chain:genesis,body_digest:[4;32],body_length:71,before_hash:Some([5;32]),after_hash:Some([6;32]),dependencies_digest:None};assert_eq!(OperationHeader::decode(&op.canonical()),Ok(op));
 let chain=op.next_chain().unwrap();let second=OperationHeader{sequence:2,previous_chain:chain,body_digest:[7;32],before_hash:None,after_hash:None,dependencies_digest:Some([8;32]),..op};assert_ne!(second.next_chain().unwrap(),chain);
 let mut bad=op.canonical();bad[176]|=8;assert!(OperationHeader::decode(&bad).is_err());let mut bad=op.canonical();bad[241]=1;assert!(OperationHeader::decode(&bad).is_err());assert!(OperationHeader::decode(&OperationHeader{previous_chain:[9;32],..op}.canonical()).is_err());
 let feed=OperationFeed{scope,writer,checkpoint:Some(OperationCheckpoint{through:1,chain,child_key:[9;32],digest:[10;32],length:1_188_909}),upper:2,chain:second.next_chain().unwrap()};
 let head=BodyHead{scope,writer,revision:3,digest:[11;32],length:313};assert_eq!(OperationFeed::decode(&feed.canonical()),Ok(feed));assert!(feed.matches_outer_identity(head));assert!(!feed.matches_outer_identity(BodyHead{writer:[12;32],..head}));
 assert!(OperationFeed::decode(&OperationFeed{upper:0,..feed}.canonical()).is_err());let empty=OperationFeed{scope,writer,checkpoint:None,upper:0,chain:genesis};assert_eq!(OperationFeed::decode(&empty.canonical()),Ok(empty));let mut bad=empty.canonical();bad[97]=1;assert!(OperationFeed::decode(&bad).is_err());
}
}

/// Source-facing relay of the original recipient's typed durable import.
/// Structural only; actual recipient/owner/generation and application
/// persistence are separately verified by the original authenticated actor.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
/// Head is durable catalog metadata only. CompleteFeed uses the same fixed
/// opaque field with a distinct typed confirmation digest; only the
/// original app can authenticate exact durable semantic prefix coverage.
pub enum TerminalReceipt{Head(BodyReceipt),Child(ChildReceipt),CompleteFeed(BodyReceipt)}
impl TerminalReceipt{
    pub fn catalog(self)->BodyHead{match self{Self::Head(r)|Self::CompleteFeed(r)=>r.head,Self::Child(r)=>r.object.catalog}}
    pub fn recipient(self)->Id{match self{Self::Head(r)|Self::CompleteFeed(r)=>r.recipient,Self::Child(r)=>r.recipient}}
    pub fn valid(self)->bool{match self{
        Self::Head(r)|Self::CompleteFeed(r)=>BodyReceipt::decode(&r.canonical())==Ok(r),
        Self::Child(r)=>ChildReceipt::decode(&r.canonical())==Ok(r),
    }}
    /// Exact original receipt binding for the local source confirmation.
    /// The actor independently binds its owner-generated local token and live
    /// owner/peer generation; this digest is not application proof by itself.
    pub fn confirmation_digest(self)->Result<Id,&'static str>{
        if !self.valid(){return Err("owned terminal receipt")}
        let mut h=Sha256::new();h.update(b"MySync app-owned terminal receipt relay v1\0");
        match self{Self::Head(r)=>{h.update([1]);h.update(r.canonical())},
            Self::Child(r)=>{h.update([2]);h.update(r.canonical())},Self::CompleteFeed(r)=>{h.update([3]);h.update(r.canonical())}}
        Ok(h.finalize().into())
    }
}
