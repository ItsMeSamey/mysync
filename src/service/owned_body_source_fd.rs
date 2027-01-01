//! App-owned opaque regular descriptor lease; no path, body storage or identity
//! accepted from wire. Broker must derive live gate from kernel app principal,
//! account/resource and authenticated peer connection before capture/range.
use centeral_sdk::owned_body::{BodyHead,BodyRead,BodyObjectRef,ChildRead,Id};
use rustix::fs::{fcntl_getfl,OFlags};
use rustix::io::{fcntl_getfd,FdFlags};
use sha2::{Digest,Sha256};
use std::{fs::{File,Metadata},io::{self,ErrorKind},os::unix::fs::{FileExt,MetadataExt}};

// Buffer bound, NOT a body size cap. All file offsets remain checked u64.
const CHUNK:usize=64*1024;
fn stale()->io::Error{io::Error::new(ErrorKind::InvalidData,"Owned resource body changed or stale")}
fn retired()->io::Error{io::Error::new(ErrorKind::Interrupted,"Owned resource lease retired")}
#[derive(Clone,Copy,PartialEq,Eq)]
struct Identity{dev:u64,ino:u64,mode:u32,nlink:u64,size:u64,mtime:i64,mtime_ns:i64,ctime:i64,ctime_ns:i64}
impl Identity{fn from(m:Metadata)->io::Result<Self>{
    if !m.is_file(){return Err(stale());}
    Ok(Self{dev:m.dev(),ino:m.ino(),mode:m.mode(),nlink:m.nlink(),size:m.len(),mtime:m.mtime(),mtime_ns:m.mtime_nsec(),ctime:m.ctime(),ctime_ns:m.ctime_nsec()})
}}
// An anonymous app-owned committed operation slice may arrive as a memfd.
// Only the immutable sealed regular object is accepted, never mutable
// unlinked scratch or an ordinary writer FD. No provider opens /proc paths.
fn verify_anonymous(file:&File,identity:Identity)->io::Result<()>{
    if identity.nlink!=0{return Ok(());}
    #[cfg(any(target_os="linux",target_os="android"))]
    {
        use rustix::fs::{fcntl_get_seals,SealFlags};
        let required=SealFlags::SHRINK|SealFlags::GROW|SealFlags::WRITE|SealFlags::SEAL;
        if fcntl_get_seals(file).is_ok_and(|flags|flags.contains(required)){return Ok(());}
    }
    Err(stale())
}
/// The only body representation retained by provider is an open readonly FD
/// during this volatile active source lease. Captured bytes are never stored.
/// Authentication, source descriptor receipt and generation binding external.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum SourceBody{Head(BodyHead),Child(BodyObjectRef)}
impl SourceBody{
    pub(super) fn catalog(self)->BodyHead{match self{Self::Head(h)=>h,Self::Child(c)=>c.catalog}}
    fn valid(self)->bool{match self{Self::Head(h)=>h.valid(),Self::Child(c)=>c.valid()}}
    fn digest(self)->Id{match self{Self::Head(h)=>h.digest,Self::Child(c)=>c.digest}}
    fn length(self)->u64{match self{Self::Head(h)=>h.length,Self::Child(c)=>c.length}}
}
#[derive(Clone,Copy)]pub(super) enum SourceRead{Head(BodyRead),Child(ChildRead)}
impl SourceRead{
    pub(super) fn body(self)->SourceBody{match self{Self::Head(r)=>SourceBody::Head(r.head),Self::Child(r)=>SourceBody::Child(r.object)}}
    fn valid(self,max:u32)->bool{match self{Self::Head(r)=>r.valid(max),Self::Child(r)=>r.valid(max)}}
    fn offset(self)->u64{match self{Self::Head(r)=>r.offset,Self::Child(r)=>r.offset}}
    fn length(self)->u32{match self{Self::Head(r)=>r.length,Self::Child(r)=>r.length}}
}
pub(super) struct OwnedBodySourceFd{file:File,body:SourceBody,identity:Identity}
impl OwnedBodySourceFd{
    // Caller obtains file via reviewed owner descriptor handoff, not path.
    // Capture hashes it exactly once. All later bounded reads use same FD.
    pub(super) fn capture(file:File,body:SourceBody,mut live:impl FnMut()->bool)->io::Result<Self>{
        if !live(){return Err(retired());}if !body.valid(){return Err(stale());}
        let flags=fcntl_getfl(&file)?;
        if flags.contains(OFlags::PATH)||flags.intersection(OFlags::ACCMODE)!=OFlags::RDONLY||!fcntl_getfd(&file)?.contains(FdFlags::CLOEXEC){return Err(stale());}
        let identity=Identity::from(file.metadata()?)?;if identity.size!=body.length(){return Err(stale());}verify_anonymous(&file,identity)?;
        let source=Self{file,body,identity};let mut hash=Sha256::new();let mut offset=0u64;let mut buf=vec![0u8;CHUNK];
        while offset<body.length(){
            if !live(){return Err(retired());}
            let n=usize::try_from((body.length()-offset).min(CHUNK as u64)).map_err(|_|stale())?;
            source.file.read_exact_at(&mut buf[..n],offset)?;hash.update(&buf[..n]);offset+=n as u64;
        }
        if !live(){return Err(retired());}
        if <[u8;32]>::from(hash.finalize())!=body.digest()||!source.unchanged()?{return Err(stale());}
        Ok(source)
    }
    pub(super) fn body(&self)->SourceBody{self.body}
    fn unchanged(&self)->io::Result<bool>{Ok(Identity::from(self.file.metadata()?)?==self.identity)}
    /// Emits bounded chunks from the exact previously captured FD only.
    /// Do not send a successful terminal marker if this returns failure;
    /// receiver must authenticate complete digest and durably import before ACK.
    /// Live check before each read/emit and after final emit; emit owns backpressure.
    pub(super) fn stream_range(&self,request:SourceRead,max_existing_frame:u32,
        mut live:impl FnMut()->bool,mut emit:impl FnMut(&[u8])->io::Result<()>)->io::Result<()> {
        if request.body()!=self.body||!request.valid(max_existing_frame)||!self.unchanged()?{return Err(stale());}
        let mut offset=request.offset();let end=offset.checked_add(u64::from(request.length())).ok_or_else(stale)?;
        let mut buf=vec![0u8;CHUNK.min(request.length() as usize)];
        while offset<end{
            if !live(){return Err(retired());}
            let n=usize::try_from((end-offset).min(buf.len() as u64)).map_err(|_|stale())?;
            self.file.read_exact_at(&mut buf[..n],offset)?;
            if !live(){return Err(retired());}if !self.unchanged()?{return Err(stale());}
            emit(&buf[..n])?;offset+=n as u64;
        }
        if !live(){return Err(retired());}if !self.unchanged()?{return Err(stale());}Ok(())
    }
}
#[cfg(test)]mod tests{
    use super::*;use centeral_sdk::owned_body::BodyScope;use std::io::Write;
    #[cfg(target_os="linux")]
    #[test]fn app_owned_sealed_memfd_child_exact_readonly_and_unsealed_refused(){
        use rustix::fs::{memfd_create,fcntl_add_seals,MemfdFlags,SealFlags};
        use std::os::fd::AsRawFd;
        let bytes=b"synthetic committed opaque op";
        let head=BodyHead{scope:BodyScope{account:[1;32],resource_incarnation:[2;32]},writer:[3;32],revision:1,digest:[4;32],length:95};
        let object=BodyObjectRef{catalog:head,child_key:[7;32],digest:Sha256::digest(bytes).into(),length:bytes.len() as u64};
        let body=SourceBody::Child(object);
        let make=|| {let mut fd=File::from(memfd_create("owned-body-test",MemfdFlags::ALLOW_SEALING|MemfdFlags::CLOEXEC).unwrap());fd.write_all(bytes).unwrap();fd};
        // This reopen is explicitly the synthetic APP'S operation. Provider
        // never accepts or resolves a path, only receives the readonly FD.
        let readonly=|fd:&File|File::open(format!("/proc/self/fd/{}",fd.as_raw_fd())).unwrap();
        let raw=make();assert_eq!(raw.metadata().unwrap().nlink(),0);
        assert!(OwnedBodySourceFd::capture(readonly(&raw),body,||true).is_err());
        fcntl_add_seals(&raw,SealFlags::SHRINK|SealFlags::GROW|SealFlags::WRITE).unwrap();
        assert!(OwnedBodySourceFd::capture(readonly(&raw),body,||true).is_err());
        fcntl_add_seals(&raw,SealFlags::SEAL).unwrap();
        assert!(OwnedBodySourceFd::capture(raw.try_clone().unwrap(),body,||true).is_err());
        // Linux may advance mtime/ctime even when sealed pwrite fails.
        // Probe immutable seals before handing off the exact readonly FD.
        assert!(raw.write_at(b"X",0).is_err());
        assert!(raw.set_len(1).is_err());
        let source=OwnedBodySourceFd::capture(readonly(&raw),body,||true).unwrap();
        let mut got=Vec::new();
        source.stream_range(SourceRead::Child(ChildRead{object,offset:0,length:bytes.len() as u32}),64*1024,||true,|chunk|{got.extend_from_slice(chunk);Ok(())}).unwrap();
        assert_eq!(got,bytes);
        // A failed write still must not weaken the original strict stamp.
        // If this kernel records the denied attempt, the old lease retires.
        assert!(raw.write_at(b"Y",0).is_err());
        let changed=!source.unchanged().unwrap();
        let mut again=Vec::new();
        let result=source.stream_range(SourceRead::Child(ChildRead{object,offset:0,length:bytes.len() as u32}),64*1024,||true,|chunk|{again.extend_from_slice(chunk);Ok(())});
        if changed {assert!(result.is_err());assert!(again.is_empty());}
        else {result.unwrap();assert_eq!(again,bytes);}
        // A no-link ordinary tmp file, even readonly and digest-exact, is
        // not an admitted anonymous immutable object.
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("ordinary");
        std::fs::write(&path,bytes).unwrap();let file=File::open(&path).unwrap();std::fs::remove_file(path).unwrap();
        assert_eq!(file.metadata().unwrap().nlink(),0);
        assert!(OwnedBodySourceFd::capture(file,body,||true).is_err());
    }
    #[test]fn actual_regular_fd_big_body_bounded_ranges_and_owner_retirement(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("synthetic-opaque.bin");
        let total=20*1024*1024+64;let mut file=File::create(&path).unwrap();let mut hash=Sha256::new();let mut left=total;
        let buf=[0x53;CHUNK];while left>0{let n=left.min(CHUNK);file.write_all(&buf[..n]).unwrap();hash.update(&buf[..n]);left-=n;}file.sync_all().unwrap();drop(file);
        let head=BodyHead{scope:BodyScope{account:[1;32],resource_incarnation:[2;32]},writer:[3;32],revision:1,digest:hash.finalize().into(),length:total as u64};
        let source=OwnedBodySourceFd::capture(File::open(&path).unwrap(),SourceBody::Head(head),||true).unwrap();
        let mut actual=Sha256::new();let mut count=0u64;let mut offset=0;
        while offset<head.length{let n=(head.length-offset).min(131072) as u32;
            source.stream_range(SourceRead::Head(BodyRead{head,offset,length:n}),131072,||true,|chunk|{assert!(chunk.len()<=CHUNK);actual.update(chunk);count+=chunk.len() as u64;Ok(())}).unwrap();offset+=u64::from(n);}
        assert_eq!(count,head.length);assert_eq!(<[u8;32]>::from(actual.finalize()),head.digest);println!("OWNED_BODY_FD_SOURCE bytes={count} max_buffer={CHUNK} same_digest=true");
        let mut active=true;let gate=std::cell::Cell::new(true);let mut calls=0;
        assert!(source.stream_range(SourceRead::Head(BodyRead{head,offset:0,length:131072}),131072,||gate.get(),|_|{calls+=1;gate.set(false);Ok(())}).is_err());assert_eq!(calls,1);
        assert!(OwnedBodySourceFd::capture(File::open(&path).unwrap(),SourceBody::Head(head),||{let old=active;active=false;old}).is_err());
        assert!(source.stream_range(SourceRead::Head(BodyRead{head:BodyHead{revision:2,..head},offset:0,length:64}),131072,||true,|_|panic!()).is_err());
        assert!(OwnedBodySourceFd::capture(std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap(),SourceBody::Head(head),||true).is_err());
        let mut writer=std::fs::OpenOptions::new().write(true).open(&path).unwrap();writer.write_all(b"changed").unwrap();writer.sync_all().unwrap();
        assert!(source.stream_range(SourceRead::Head(BodyRead{head,offset:0,length:64}),131072,||true,|_|panic!()).is_err());
        assert!(OwnedBodySourceFd::capture(File::open(&path).unwrap(),SourceBody::Head(head),||true).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(),1);
    }
}
