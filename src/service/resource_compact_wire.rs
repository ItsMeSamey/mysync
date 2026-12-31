// Compact outer resource representation. Preserve the existing generation,
// authorization, inventory, debt, chunk-assembly and exact durable block path.
use super::{PeerFrame, ResourceMutation, ResourceMutationChunkKind,
    ResourceRecord, SizeLimitedVecWriter, MAX_RELIABLE_PAYLOAD_CHUNK,
    MAX_RESOURCE_MUTATION_BYTES, MAX_RESOURCE_PATH_BYTES, serialized_size_with_limit,
    storage_id, valid_resource_mutation_id, valid_resource_record_shape};
use serde::{Deserialize, Serialize};
use std::io::Write;

const FAMILY: &[u8;4] = b"CMRM";
const MAGIC: &[u8;5] = b"CMRM\x01";
const HEADER: usize = 13;

#[derive(Clone,Copy,Serialize)]
#[serde(tag="type",rename_all="snake_case")]
pub(super) enum KindRef<'a> {
    CoreBlock,
    FilePut { path: &'a str },
    CoreChunk { index: u32, total: u32 },
    FileChunk { path: &'a str, index: u32, total: u32 },
}
#[derive(Deserialize)]
#[serde(tag="type",rename_all="snake_case",deny_unknown_fields)]
enum Kind {
    CoreBlock,
    FilePut { path: String },
    CoreChunk { index: u32, total: u32 },
    FileChunk { path: String, index: u32, total: u32 },
}
#[derive(Serialize)]
struct MetadataRef<'a> {
    group_id: &'a str,
    resource: &'a ResourceRecord,
    mutation_id: &'a str,
    kind: KindRef<'a>,
}
// Compact metadata is new protocol shape: reject ambiguity at every object
// level, while preserving the existing ResourceRecord serialization bytes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictKey {
    app_id: String,
    resource_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictResource {
    key: StrictKey,
    display_name: String,
    kind: super::ResourceKind,
    public_key: String,
    #[serde(deserialize_with="unique_metadata")]
    metadata: std::collections::BTreeMap<String,String>,
}
fn unique_metadata<'de,D:serde::Deserializer<'de>>(deserializer:D)
    ->Result<std::collections::BTreeMap<String,String>,D::Error>{
    struct Unique;
    impl<'de> serde::de::Visitor<'de> for Unique {
        type Value=std::collections::BTreeMap<String,String>;
        fn expecting(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
            f.write_str("a resource metadata object with unique keys")
        }
        fn visit_map<M:serde::de::MapAccess<'de>>(self,mut map:M)->Result<Self::Value,M::Error>{
            let mut result=Self::Value::new();
            while let Some((k,v))=map.next_entry::<String,String>()? {
                if result.insert(k,v).is_some(){return Err(serde::de::Error::custom("duplicate resource metadata key"));}
            }
            Ok(result)
        }
    }
    deserializer.deserialize_map(Unique)
}
impl From<StrictResource> for ResourceRecord {
    fn from(r:StrictResource)->Self{Self{
        key:centeral_sdk::protocol::ResourceKey{app_id:r.key.app_id,resource_id:r.key.resource_id},
        display_name:r.display_name,kind:r.kind,public_key:r.public_key,metadata:r.metadata,
    }}
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireMetadata {
    group_id: String,
    resource: StrictResource,
    mutation_id: String,
    kind: Kind,
}
struct Metadata {
    group_id: String,
    resource: ResourceRecord,
    mutation_id: String,
    kind: Kind,
}
pub(super) struct FrameRef<'a> {
    pub group_id: &'a str,
    pub resource: &'a ResourceRecord,
    pub mutation_id: &'a str,
    pub kind: KindRef<'a>,
    pub payload: &'a [u8],
}
#[derive(Clone,Copy)]
pub(super) struct Layout {
    metadata: usize,
    pub total: usize,
}
pub(super) fn recognized(bytes: &[u8]) -> bool { bytes.starts_with(FAMILY) }

fn valid_common(group_id:&str,resource:&ResourceRecord,mutation_id:&str,raw:usize)->bool{
    group_id.len()<=1024 && valid_resource_record_shape(resource)
        && valid_resource_mutation_id(mutation_id,&storage_id(&resource.key))
        // Sender already splits every larger raw block/file at this exact limit.
        && raw<=MAX_RELIABLE_PAYLOAD_CHUNK && raw<=MAX_RESOURCE_MUTATION_BYTES
}
fn valid_path(path:&str)->bool{
    path.len()<=MAX_RESOURCE_PATH_BYTES && super::canonical_file_path(path).is_ok()
}
fn valid_chunk(index:u32,total:u32)->bool{
    total>0 && total<=MAX_RESOURCE_MUTATION_BYTES.div_ceil(MAX_RELIABLE_PAYLOAD_CHUNK) as u32 && index<total
}
impl<'a> FrameRef<'a> {
    fn metadata(&self)->MetadataRef<'a>{
        MetadataRef {group_id:self.group_id,resource:self.resource,mutation_id:self.mutation_id,kind:self.kind}
    }
    pub(super) fn layout(&self)->Result<Layout,String>{
        if !valid_common(self.group_id,self.resource,self.mutation_id,self.payload.len()) {
            return Err("invalid compact resource metadata or payload bound".into());
        }
        // Do not allocate a raw copy here. Production chunking and path shape
        // are unchanged; the receive path revalidates the existing frame kind.
        use super::ResourceKind::*;
        let valid=match (self.resource.kind,self.kind) {
            (KeyValue|AppendOnlyLog,KindRef::CoreBlock)=>true,
            (Hyperdrive|BlobStore,KindRef::FilePut{path})=>valid_path(path),
            (KeyValue|AppendOnlyLog,KindRef::CoreChunk{index,total})=>valid_chunk(index,total),
            (Hyperdrive|BlobStore,KindRef::FileChunk{path,index,total})=>valid_path(path)&&valid_chunk(index,total),
            _=>false,
        };
        if !valid{return Err("invalid compact resource kind or chunk bounds".into());}
        let available=crate::net::MAX_PEER_FRAME_SIZE.checked_sub(HEADER)
            .and_then(|n|n.checked_sub(self.payload.len())).ok_or("compact resource frame exceeds transport limit")?;
        let metadata=serialized_size_with_limit(&self.metadata(),available)?;
        if metadata==0{return Err("empty compact resource metadata".into());}
        let total=HEADER.checked_add(metadata).and_then(|n|n.checked_add(self.payload.len())).ok_or("compact resource length overflow")?;
        if total>crate::net::MAX_PEER_FRAME_SIZE || u32::try_from(metadata).is_err() || u32::try_from(self.payload.len()).is_err(){
            return Err("compact resource frame exceeds transport limit".into());
        }
        Ok(Layout{metadata,total})
    }
    // Caller must acquire existing reserve_peer_frame_serialization(layout.total)
    // before this allocation. No alternate transport or storage encoding.
    pub(super) fn encode(&self,layout:Layout)->Result<Vec<u8>,String>{
        let exact=self.layout()?;
        if exact.metadata!=layout.metadata||exact.total!=layout.total{return Err("compact resource layout changed".into());}
        let mut writer=SizeLimitedVecWriter::new(layout.total);
        writer.bytes.try_reserve_exact(layout.total).map_err(|e|e.to_string())?;
        writer.write_all(MAGIC).map_err(|e|e.to_string())?;
        writer.write_all(&(layout.metadata as u32).to_be_bytes()).map_err(|e|e.to_string())?;
        writer.write_all(&(self.payload.len() as u32).to_be_bytes()).map_err(|e|e.to_string())?;
        serde_json::to_writer(&mut writer,&self.metadata()).map_err(|e|e.to_string())?;
        if writer.bytes.len()!=HEADER+layout.metadata{return Err("compact metadata length changed".into());}
        writer.write_all(self.payload).map_err(|e|e.to_string())?;
        let out=writer.into_inner();
        if out.len()!=layout.total{return Err("compact resource frame length changed".into());}
        Ok(out)
    }
}

fn parse_header(bytes:&[u8])->Result<(Metadata,&[u8]),String>{
    if bytes.len()<HEADER||bytes.len()>crate::net::MAX_PEER_FRAME_SIZE||!bytes.starts_with(MAGIC){
        return Err("unsupported compact resource frame".into());
    }
    let meta_len=u32::from_be_bytes(bytes[5..9].try_into().map_err(|_|"invalid metadata length")?) as usize;
    let raw_len=u32::from_be_bytes(bytes[9..13].try_into().map_err(|_|"invalid raw length")?) as usize;
    if meta_len==0||raw_len>MAX_RELIABLE_PAYLOAD_CHUNK||raw_len>MAX_RESOURCE_MUTATION_BYTES{
        return Err("invalid compact resource component bounds".into());
    }
    let meta_end=HEADER.checked_add(meta_len).ok_or("compact resource header overflow")?;
    if meta_end.checked_add(raw_len)!=Some(bytes.len()){return Err("compact resource frame length mismatch".into());}
    let wire:WireMetadata=serde_json::from_slice(&bytes[HEADER..meta_end]).map_err(|e|e.to_string())?;
    let meta=Metadata{group_id:wire.group_id,resource:wire.resource.into(),mutation_id:wire.mutation_id,kind:wire.kind};
    if !valid_common(&meta.group_id,&meta.resource,&meta.mutation_id,raw_len){return Err("invalid compact resource metadata".into());}
    use super::ResourceKind::*;
    let valid=match (meta.resource.kind,&meta.kind){
        (KeyValue|AppendOnlyLog,Kind::CoreBlock)=>true,
        (Hyperdrive|BlobStore,Kind::FilePut{path})=>valid_path(path),
        (KeyValue|AppendOnlyLog,Kind::CoreChunk{index,total})=>valid_chunk(*index,*total),
        (Hyperdrive|BlobStore,Kind::FileChunk{path,index,total})=>valid_path(path)&&valid_chunk(*index,*total),
        _=>false,
    };
    if !valid{return Err("invalid compact resource kind or chunk bounds".into());}
    Ok((meta,&bytes[meta_end..]))
}
pub(super) fn decode(bytes:&[u8])->Result<PeerFrame,String>{
    let (m,payload)=parse_header(bytes)?;
    let mut raw=Vec::new();raw.try_reserve_exact(payload.len()).map_err(|e|e.to_string())?;raw.extend_from_slice(payload);
    let Metadata{group_id,resource,mutation_id,kind}=m;
    let frame=match kind{
        Kind::CoreBlock=>PeerFrame::ResourceMutation{group_id,resource,mutation_id,mutation:ResourceMutation::CoreBlock{block:raw}},
        Kind::FilePut{path}=>PeerFrame::ResourceMutation{group_id,resource,mutation_id,mutation:ResourceMutation::FilePut{path,bytes:raw}},
        Kind::CoreChunk{index,total}=>PeerFrame::ResourceMutationChunk{group_id,resource,mutation_id,kind:ResourceMutationChunkKind::CoreBlock,index,total,bytes:raw},
        Kind::FileChunk{path,index,total}=>PeerFrame::ResourceMutationChunk{group_id,resource,mutation_id,kind:ResourceMutationChunkKind::FilePut{path},index,total,bytes:raw},
    };
    // Exact production receive policy follows in handle_peer_frame_encoding;
    // no trust/account/route/auth decision is made by this byte codec.
    Ok(frame)
}
impl super::CenteralService {
    pub(super) fn resource_compact_negotiated(&self,peer:&[u8;32],generation:u64)->bool{
        self.resource_compact_sent_hello.supports(peer,generation)
            && self.resource_compact_received_hello.supports(peer,generation)
    }
    pub(super) async fn resource_compact_receive_allowed(&self,peer:[u8;32],generation:u64)->bool{
        if !self.resource_compact_negotiated(&peer,generation){return false}
        let state=self.state.lock().await;
        let accounts=self.peer_accounts.read().unwrap_or_else(|e|e.into_inner());
        accounts.get(&peer).is_some_and(|account|super::linked_device_for_account(&state,peer,account))
    }
    pub(super) async fn send_compact_resource_bytes(
        &self,target:&super::PeerReplayRequest,resource:&ResourceRecord,owner:Option<&str>,
        bytes:std::sync::Arc<[u8]>,requires_scope:bool,
    )->Result<(),String>{
        // The original queue admission owns the linked account and current
        // native generation. Recheck representation and original resource
        // authority at that exact commit, not before a cancellable await.
        self.send_own_device_bytes_with_admission(target,bytes,requires_scope,|state|{
            if !self.resource_compact_negotiated(&target.peer,target.generation)
                || !state.resources.iter().any(|r|r==resource)
                || state.pending_resource_deletions.contains(&resource.key)
                || state.resource_owners.get(&super::resource_entity_id(&resource.key)).map(String::as_str)!=owner
            {
                return Err("compact resource route or original authority changed".into())
            }
            Ok(())
        }).await.map_err(|(_,error)|error)
    }
}

// Private test-only pause after one actual normal chunk send; absent in
// release. Exact fixture resource, one use, no production timer/retry.
#[cfg(test)]
pub(super) struct ChunkGate {
    pub resource:centeral_sdk::protocol::ResourceKey,
    pub ready:tokio::sync::oneshot::Sender<(String,u32)>,
    pub release:tokio::sync::oneshot::Receiver<()>,
}
#[cfg(test)]
impl super::CenteralService {
    pub(super) async fn compact_after_first_chunk_test(&self,resource:&ResourceRecord,mutation_id:&str,index:u32,total:u32)->Result<(),String>{
        if index!=0||total<=1{return Ok(())}
        let gate={
            let mut slot=self.resource_compact_test_chunk_gate.lock().unwrap_or_else(|e|e.into_inner());
            if slot.as_ref().is_some_and(|g|g.resource==resource.key){slot.take()}else{None}
        };
        if let Some(g)=gate{
            g.ready.send((mutation_id.to_owned(),total)).map_err(|_|"owned test chunk observer retired".to_owned())?;
            g.release.await.map_err(|_|"owned test chunk release retired".to_owned())?;
        }
        Ok(())
    }
}
#[cfg(test)]
pub(super) fn observed_chunk_total(bytes:&[u8])->Result<Option<u32>,String>{
    let (m,_)=parse_header(bytes)?;
    Ok(match m.kind{Kind::CoreChunk{total,..}|Kind::FileChunk{total,..}=>Some(total),_=>None})
}
#[cfg(test)]
pub(super) fn observed_body_digest(bytes:&[u8])->Result<String,String>{
    use sha2::{Digest,Sha256};
    let (_,payload)=parse_header(bytes)?;
    Ok(hex::encode(Sha256::digest(payload)))
}
#[cfg(test)]
pub(super) fn observed_tag(bytes:&[u8])->Result<(&'static str,String,usize,Option<u32>),String>{
    let (m,payload)=parse_header(bytes)?;
    let (tag,index)=match m.kind{Kind::CoreBlock|Kind::FilePut{..}=>("resource_mutation",None),Kind::CoreChunk{index,..}|Kind::FileChunk{index,..}=>("resource_mutation_chunk",Some(index))};
    Ok((tag,m.mutation_id,payload.len(),index))
}

#[cfg(test)]
mod tests{
 use super::*;
 use crate::service::{ResourceMutationFrameRef,ResourceMutationRef,ResourceMutationChunkFrameRef,
    serialize_with_limit,seal_app_data,open_app_data,encode_core_entry};
 use centeral_core::kv::{KvOp,Revision};
 use centeral_sdk::protocol::{ResourceKey,ResourceKind};
 use std::collections::BTreeMap;
 fn resource(kind:ResourceKind)->ResourceRecord{
   ResourceRecord{key:ResourceKey{app_id:"app.smallthingz.control".into(),resource_id:"account-only-v1:control.browser-sync.v1".into()},
     display_name:"Owned synthetic resource".into(),kind,public_key:"ab".repeat(32),metadata:BTreeMap::new()}
 }
 fn mid(r:&ResourceRecord)->String{format!("{:016x}{}{}{:016x}",1,"cd".repeat(32),storage_id(&r.key),2)}
 fn current_body(r:&ResourceRecord,mid:&str,raw:&[u8])->Vec<u8>{
   serialize_with_limit(&ResourceMutationFrameRef{frame:"resource_mutation",group_id:"",resource:r,mutation_id:mid,mutation:ResourceMutationRef::CoreBlock{block:raw}},crate::net::MAX_PEER_FRAME_SIZE).unwrap()
 }
 fn assert_core(frame:PeerFrame,r:&ResourceRecord,id:&str,raw:&[u8]){
   let PeerFrame::ResourceMutation{group_id,resource,mutation_id,mutation:ResourceMutation::CoreBlock{block}}=frame else {panic!("not core mutation")};
   assert!(group_id.is_empty());assert_eq!(&resource,r);assert_eq!(mutation_id,id);assert_eq!(block,raw);
   assert_eq!(encode_core_entry(id,&block).unwrap(),encode_core_entry(id,raw).unwrap());
 }
 #[test]
 fn actual_current_outer_codec_exact_opaque_kv_and_per_tag_bytes(){
   let r=resource(ResourceKind::KeyValue);let id=mid(&r);assert_eq!(id.len(),160);
   let key=format!("writer/{}/blob/{}/0","ab".repeat(32),"cd".repeat(32));assert_eq!(key.len(),143);
   // Same exact clear envelope and account/resource AEAD path; ciphertext
   // byte vector is shared between both serializers, never printed.
   let mut envelope=b"CCS1".to_vec();envelope.extend_from_slice(&(key.len() as u16).to_be_bytes());envelope.extend_from_slice(key.as_bytes());
   envelope.extend((0..32768).map(|i|(i%256) as u8));
   let sealed=seal_app_data(&[7;32],envelope.clone()).unwrap();assert_eq!(sealed.len(),32963);
   let op=KvOp::put(key,sealed.clone(),Revision{counter:1,writer:[9;32]}).unwrap();let block=op.encode().unwrap();
   let old=current_body(&r,&id,&block);
   let f=FrameRef{group_id:"",resource:&r,mutation_id:&id,kind:KindRef::CoreBlock,payload:&block};
   let new=f.encode(f.layout().unwrap()).unwrap();
   assert_core(serde_json::from_slice(&old).unwrap(),&r,&id,&block);
   assert_core(decode(&new).unwrap(),&r,&id,&block);
   assert_eq!(KvOp::decode(&block).unwrap(),op);assert_eq!(open_app_data(&[7;32],sealed).unwrap(),envelope);
   assert_eq!(observed_tag(&new).unwrap(),("resource_mutation",id,block.len(),None));
   assert!(new.len()*2<old.len());
   println!("RESOURCE_COMPACT_CODEC tag=resource_mutation baseline_bytes={} candidate_bytes={} raw_block_bytes={} logical_bytes=32768",old.len(),new.len(),block.len());
 }
 #[test]
 fn actual_current_outer_codec_chunk_preserves_exact_bytes_order_and_size(){
   let r=resource(ResourceKind::Hyperdrive);let id=mid(&r);
   let raw=(0..MAX_RELIABLE_PAYLOAD_CHUNK).map(|i|(i%256) as u8).collect::<Vec<_>>();
   let kind=ResourceMutationChunkKind::FilePut{path:"folder/file".into()};
   let old=serialize_with_limit(&ResourceMutationChunkFrameRef{frame:"resource_mutation_chunk",group_id:"g",resource:&r,mutation_id:&id,kind:&kind,index:1,total:2,bytes:&raw},crate::net::MAX_PEER_FRAME_SIZE).unwrap();
   let f=FrameRef{group_id:"g",resource:&r,mutation_id:&id,kind:KindRef::FileChunk{path:"folder/file",index:1,total:2},payload:&raw};
   let new=f.encode(f.layout().unwrap()).unwrap();
   for frame in [serde_json::from_slice(&old).unwrap(),decode(&new).unwrap()]{
    let PeerFrame::ResourceMutationChunk{group_id,resource,mutation_id,kind:got,index,total,bytes}=frame else {panic!("not chunk")};
    assert_eq!(group_id,"g");assert_eq!(resource,r);assert_eq!(mutation_id,id);assert!(got==kind);assert_eq!((index,total),(1,2));assert_eq!(bytes,raw);
   }
   assert_eq!(observed_tag(&new).unwrap(),("resource_mutation_chunk",id,raw.len(),Some(1)));assert!(new.len()*2<old.len());
   println!("RESOURCE_COMPACT_CODEC tag=resource_mutation_chunk baseline_bytes={} candidate_bytes={} raw_chunk_bytes={}",old.len(),new.len(),raw.len());
 }
 #[test]
 fn actual_current_outer_codec_rejects_malformed_family_and_bounds(){
   let r=resource(ResourceKind::KeyValue);let id=mid(&r);let raw=[0,1,255];
   let f=FrameRef{group_id:"",resource:&r,mutation_id:&id,kind:KindRef::CoreBlock,payload:&raw};let good=f.encode(f.layout().unwrap()).unwrap();
   for n in 4..HEADER{assert!(recognized(&good[..n]));assert!(decode(&good[..n]).is_err());}
   let mut wrong=good.clone();wrong[4]=2;assert!(recognized(&wrong)&&decode(&wrong).is_err());
   let mut trailing=good.clone();trailing.push(0);assert!(decode(&trailing).is_err());
   let mut length=good.clone();length[9..13].copy_from_slice(&u32::MAX.to_be_bytes());assert!(decode(&length).is_err());
   let bad=FrameRef{group_id:"",resource:&r,mutation_id:&id,kind:KindRef::CoreChunk{index:2,total:2},payload:&raw};assert!(bad.layout().is_err());
   let bad=FrameRef{group_id:"",resource:&r,mutation_id:&id,kind:KindRef::FilePut{path:"x"},payload:&raw};assert!(bad.layout().is_err());
   let empty=FrameRef{group_id:"",resource:&r,mutation_id:&id,kind:KindRef::CoreChunk{index:0,total:1},payload:&[]};let encoded=empty.encode(empty.layout().unwrap()).unwrap();assert!(decode(&encoded).is_ok());
   println!("RESOURCE_COMPACT_CODEC malformed_family_bounds_refused exact_empty_chunk_preserved");
 }
 #[test]
 fn actual_compact_metadata_duplicate_fields_and_invalid_path_refused(){
   let r=resource(ResourceKind::Hyperdrive);let id=mid(&r);let data=[1,2,3];
   let f=FrameRef{group_id:"g",resource:&r,mutation_id:&id,kind:KindRef::FileChunk{path:"folder/file",index:1,total:2},payload:&data};
   let good=f.encode(f.layout().unwrap()).unwrap();
   let n=u32::from_be_bytes(good[5..9].try_into().unwrap()) as usize;
   let header=std::str::from_utf8(&good[HEADER..HEADER+n]).unwrap();
   let mutate=|from:&str,to:&str|{
      assert_eq!(header.matches(from).count(),1,"exact fixture field");
      let h=header.replacen(from,to,1);let mut out=Vec::new();
      out.extend_from_slice(MAGIC);out.extend_from_slice(&(h.len() as u32).to_be_bytes());
      out.extend_from_slice(&(data.len() as u32).to_be_bytes());out.extend_from_slice(h.as_bytes());out.extend_from_slice(&data);out
   };
   for (from,to) in [
      (r#""group_id":"g""#,r#""group_id":"g","group_id":"other""#),
      (r#""kind":{"type":"file_chunk""#,r#""kind":{"type":"file_chunk","type":"file_chunk""#),
      (r#""index":1"#,r#""index":1,"index":0"#),
      (r#""display_name":"Owned synthetic resource""#,r#""display_name":"Owned synthetic resource","display_name":"other""#),
      (r#""app_id":"app.smallthingz.control""#,r#""app_id":"app.smallthingz.control","app_id":"other.app""#),
      (r#""metadata":{}"#,r#""metadata":{"x":"first","x":"second"}"#),
      (r#""metadata":{}"#,r#""metadata":{},"unknown":1"#),
      (r#""path":"folder/file""#,r#""path":"/""#),
      (r#""path":"folder/file""#,r#""path":"../../escape""#),
      (r#""path":"folder/file""#,r#""path":""""#),
   ]{let malformed=mutate(from,to);assert!(recognized(&malformed));assert!(decode(&malformed).is_err(),"accepted {to}");}
   let long="x".repeat(MAX_RESOURCE_PATH_BYTES+1);
   let bad=FrameRef{group_id:"g",resource:&r,mutation_id:&id,kind:KindRef::FilePut{path:&long},payload:&data};assert!(bad.layout().is_err());
   // Existing legal relative, absolute, and normalizable wire spellings are
   // preserved byte-for-byte, not reinterpreted by the outer codec.
   for path in ["folder/file","/folder/file","folder/./file","folder/child/../file"]{
       let f=FrameRef{group_id:"g",resource:&r,mutation_id:&id,kind:KindRef::FilePut{path},payload:&data};
       let encoded=f.encode(f.layout().unwrap()).unwrap();
       let PeerFrame::ResourceMutation{mutation:ResourceMutation::FilePut{path:got,bytes},..}=decode(&encoded).unwrap()else{panic!("file put")};
       assert_eq!(got,path);assert_eq!(bytes,data);
   }
   println!("RESOURCE_COMPACT_CODEC duplicate_fields_metadata_and_invalid_path_refused lawful_aliases_exact");
 }

}
