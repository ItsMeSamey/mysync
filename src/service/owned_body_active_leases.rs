//! Volatile provider source lease registry. No durable rows/body, no paths,
//! no app/peer identity from caller bytes. Original authenticated generation,
//! owner and scoped current head admission external; existing scope permit
//! bounds concurrency and is retained by each actual source lease.
use super::owned_body_source_fd::{OwnedBodySourceFd,SourceBody,SourceRead};
use centeral_sdk::owned_body::{BodyHead,Id};
use std::{collections::BTreeMap,sync::{Arc,atomic::{AtomicBool,Ordering}},io};
use tokio::sync::OwnedSemaphorePermit;
type Token=[u8;16];
#[derive(Clone,Copy,Debug,PartialEq,Eq,PartialOrd,Ord)]
pub(super) struct Key{pub peer:Id,pub generation:u64,pub token:Token}
impl Key{fn valid(self)->bool{self.peer!=[0;32]&&self.generation!=0&&self.token!=[0;16]}}
#[derive(Clone,Copy,PartialEq,Eq)]
pub(super) struct Admission{pub key:Key,pub owner_generation:Id,pub body:SourceBody}
impl Admission{fn valid(self)->bool{self.key.valid()&&self.owner_generation!=[0;32]&&self.body.catalog().valid()}}
struct Source{admission:Admission,fd:OwnedBodySourceFd,retired:AtomicBool,busy:AtomicBool,_permit:OwnedSemaphorePermit}
impl Source{fn live(&self)->bool{!self.retired.load(Ordering::Acquire)}}
/// Only an admitted source actor can hold this worker. The table refuses
/// clones after retirement, and old spool unlink proof waits until every
/// worker drops, even if a cancellation raced a current emit/backpressure.
pub(super) struct Worker(Arc<Source>);
impl Drop for Worker{fn drop(&mut self){self.0.busy.store(false,Ordering::Release);}}
impl Worker{
    pub(super) fn stream(&mut self,exact:Admission,read:SourceRead,max_frame:u32,mut owner_live:impl FnMut()->bool,emit:impl FnMut(&[u8])->io::Result<()>)->io::Result<()>{
        if exact!=self.0.admission||read.body()!=exact.body{return Err(io::Error::new(io::ErrorKind::PermissionDenied,"Owned body source admission changed"));}
        self.0.fd.stream_range(read,max_frame,||self.0.live()&&owner_live(),emit)
    }
}
#[derive(Default)]pub(super) struct Sources{rows:BTreeMap<Key,Arc<Source>>}
impl Sources{
    pub(super) fn contains_key(&self,key:Key)->bool{self.rows.contains_key(&key)}
    // Caller must: (1) prove exact current head/owner/peer; (2) acquire
    // existing scope semaphore; (3) capture original reviewed fd outside
    // state lock; (4) revalidate exact same authority/current head before
    // inserting. Never admit a superseded head even if its file remains.
    pub(super) fn insert(&mut self,admission:Admission,fd:OwnedBodySourceFd,permit:OwnedSemaphorePermit)->Result<(),&'static str>{
        if !admission.valid()||fd.body()!=admission.body||self.rows.contains_key(&admission.key){return Err("body-lease");}
        self.rows.insert(admission.key,Arc::new(Source{admission,fd,retired:AtomicBool::new(false),busy:AtomicBool::new(false),_permit:permit}));Ok(())
    }
    pub(super) fn worker(&self,exact:Admission)->Result<Worker,&'static str>{let source=self.rows.get(&exact.key).ok_or("body-lease")?;
        if source.admission!=exact||!source.live()||source.busy.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_err(){return Err("body-lease");}Ok(Worker(source.clone()))}
    pub(super) fn retire(&mut self,exact:Admission)->Result<(),&'static str>{let source=self.rows.get(&exact.key).ok_or("body-lease")?;
        if source.admission!=exact{return Err("body-lease");}source.retired.store(true,Ordering::Release);self.collect();Ok(())}
    pub(super) fn retire_generation(&mut self,peer:Id,generation:u64){for source in self.rows.values(){if source.admission.key.peer==peer&&source.admission.key.generation==generation{source.retired.store(true,Ordering::Release);}}self.collect();}
    pub(super) fn retire_owner(&mut self,owner:Id){for source in self.rows.values(){if source.admission.owner_generation==owner{source.retired.store(true,Ordering::Release);}}self.collect();}
    /// Under original table lock, no worker can be acquired after retirement.
    /// Preserve canceled rows until last original worker actually dropped.
    pub(super) fn collect(&mut self){self.rows.retain(|_,source|source.live()||Arc::strong_count(source)>1);}
    /// The real source-broker calls after exact current newer head committed
    /// and old new-open gate permanently closed. False includes canceled but
    /// still-running old workers. No retained descriptor or possible late
    /// emission when true; app can then independently prove durable superset
    /// and retire old local export. This is not legacy provider-log GC proof.
    pub(super) fn no_old_source(&mut self,old:BodyHead)->bool{self.collect();!self.rows.values().any(|s|s.admission.body.catalog()==old)}
}

#[cfg(test)]mod tests{
use super::*;use centeral_sdk::owned_body::{BodyScope,BodyRead,BodyObjectRef,ChildRead};use sha2::{Sha256,Digest};use std::fs::File;use std::io::Write;
#[test]fn original_fd_single_worker_retirement_waits_for_terminal_drop(){
    let d=tempfile::tempdir().unwrap();let p=d.path().join("synthetic.bin");File::create(&p).unwrap().write_all(b"opaque").unwrap();
    let head=BodyHead{scope:BodyScope{account:[1;32],resource_incarnation:[2;32]},writer:[3;32],revision:1,digest:Sha256::digest(b"opaque").into(),length:6};
    let admission=Admission{key:Key{peer:[4;32],generation:5,token:[6;16]},owner_generation:[7;32],body:SourceBody::Head(head)};
    let semaphore=Arc::new(tokio::sync::Semaphore::new(1));let mut sources=Sources::default();let fd=OwnedBodySourceFd::capture(File::open(&p).unwrap(),SourceBody::Head(head),||true).unwrap();
    assert!(sources.insert(Admission{body:SourceBody::Head(BodyHead{revision:2,..head}),..admission},fd,semaphore.clone().try_acquire_owned().unwrap()).is_err());
    let fd=OwnedBodySourceFd::capture(File::open(&p).unwrap(),SourceBody::Head(head),||true).unwrap();sources.insert(admission,fd,semaphore.clone().try_acquire_owned().unwrap()).unwrap();
    assert_eq!(semaphore.available_permits(),0);assert!(sources.worker(Admission{owner_generation:[8;32],..admission}).is_err());
    let mut worker=sources.worker(admission).unwrap();assert!(sources.worker(admission).is_err());let range=BodyRead{head,offset:0,length:6};let mut actual=Vec::new();worker.stream(admission,SourceRead::Head(range),65536,||true,|b|{actual.extend_from_slice(b);Ok(())}).unwrap();assert_eq!(actual,b"opaque");
    assert!(!sources.no_old_source(head));sources.retire_generation(admission.key.peer,admission.key.generation+1);assert!(!sources.no_old_source(head));
    sources.retire(admission).unwrap();assert!(sources.worker(admission).is_err());assert!(worker.stream(admission,SourceRead::Head(range),65536,||true,|_|panic!()).is_err());assert!(!sources.no_old_source(head));assert_eq!(semaphore.available_permits(),0);
    drop(worker);assert!(sources.no_old_source(head));assert_eq!(semaphore.available_permits(),1);
    let catalog=BodyHead{length:249,digest:[9;32],..head};let object=BodyObjectRef{catalog,child_key:[10;32],digest:head.digest,length:6};
    let child=Admission{key:Key{token:[11;16],..admission.key},body:SourceBody::Child(object),..admission};
    let fd=OwnedBodySourceFd::capture(File::open(&p).unwrap(),SourceBody::Child(object),||true).unwrap();sources.insert(child,fd,semaphore.clone().try_acquire_owned().unwrap()).unwrap();
    let mut reader=sources.worker(child).unwrap();let mut actual=Vec::new();let request=ChildRead{object,offset:1,length:4};
    reader.stream(child,SourceRead::Child(request),65536,||true,|b|{actual.extend_from_slice(b);Ok(())}).unwrap();assert_eq!(actual,b"paqu");
    assert!(reader.stream(child,SourceRead::Head(range),65536,||true,|_|panic!()).is_err());assert!(!sources.no_old_source(catalog));sources.retire(child).unwrap();drop(reader);assert!(sources.no_old_source(catalog));
}
}
