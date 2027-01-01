//! Volatile app-source demand admission. The broker's original scope/owner/
//! peer authentication and current-head gate must be held during begin and
//! complete. No provider path, payload, durable request or new transport.
use super::owned_body_active_leases::{Admission,Key,Sources};
use super::owned_body_source_fd::{OwnedBodySourceFd,SourceBody};
use centeral_sdk::owned_body::{BodyHead,BodyObjectRef,ChildSelector,Id};
use std::{fs::File,collections::BTreeMap,sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}}};
use tokio::sync::OwnedSemaphorePermit;

#[derive(Clone,Copy,PartialEq,Eq)]
pub(super) enum Selector {
    Head(BodyHead),
    Child(ChildSelector),
    Object(BodyObjectRef),
}
impl Selector {
    fn head(self)->BodyHead { match self {Self::Head(h)=>h,Self::Child(s)=>s.catalog,Self::Object(o)=>o.catalog} }
    fn valid(self)->bool {match self {Self::Head(h)=>h.valid(),Self::Child(s)=>s.valid(),Self::Object(o)=>o.valid()}}
    fn matches(self,body:SourceBody)->bool {
        match (self,body) {(Self::Head(h),SourceBody::Head(b))=>h==b,
            (Self::Child(s),SourceBody::Child(b))=>s.matches(b),(Self::Object(o),SourceBody::Child(b))=>o==b,_=>false}
    }
}
#[derive(Clone,Copy,PartialEq,Eq)]
pub(super) struct Exact {pub key:Key,pub owner_generation:Id,pub selector:Selector}
impl Exact {
    fn valid(self)->bool {self.key.peer!=[0;32]&&self.key.generation!=0&&self.key.token!=[0;16]
        &&self.owner_generation!=[0;32]&&self.selector.valid()}
}
struct Pending {
    exact:Exact, canceled:AtomicBool, capture:AtomicBool,
    // One original existing scope permit from demand through source lifetime.
    permit:Mutex<Option<OwnedSemaphorePermit>>,
}
impl Pending {
    fn live(&self)->bool {!self.canceled.load(Ordering::Acquire)}
}
pub(super) struct Capture(Arc<Pending>);
impl Capture {
    /// Use while obtaining and hashing the exact app-supplied read-only FD.
    /// Owner actor additionally checks the original OS caller and scope.
    pub(super) fn live(&self)->bool {self.0.live()}
    pub(super) fn exact(&self)->Exact {self.0.exact}
    /// Consume the capture token into the descriptor, so retirement cannot
    /// race an independently dropped ticket and provider-owned captured FD.
    pub(super) fn resolve(self,file:File,body:SourceBody,mut owner_live:impl FnMut()->bool)
        ->Result<ResolvedCapture,std::io::Error>{
        if !self.exact().selector.matches(body)||!self.live(){
            return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied,"Owned body demand selector changed"));
        }
        let fd=OwnedBodySourceFd::capture(file,body,||self.live()&&owner_live())?;
        Ok(ResolvedCapture{fd,ticket:self})
    }
}
impl Drop for Capture {
    fn drop(&mut self){self.0.canceled.store(true,Ordering::Release);}
}
// Field order ensures descriptor drops before ticket if resolution is
// abandoned. Neither is exposed separately to the broker.
pub(super) struct ResolvedCapture {fd:OwnedBodySourceFd,ticket:Capture}
#[derive(Default)]
pub(super) struct Demands {rows:BTreeMap<Key,Arc<Pending>>}
impl Demands {
    /// Caller holds authoritative current gate; queue only after an existing
    /// scope permit. Duplicate token/selector never wakes the app twice.
    pub(super) fn begin(&mut self,exact:Exact,permit:OwnedSemaphorePermit,sources:&Sources,
        mut current:impl FnMut(Exact)->bool)->Result<(),&'static str>{
        self.collect();
        if !exact.valid()||!current(exact)||self.rows.contains_key(&exact.key)||sources.contains_key(exact.key){return Err("body-demand");}
        self.rows.insert(exact.key,Arc::new(Pending{exact,canceled:AtomicBool::new(false),
            capture:AtomicBool::new(false),permit:Mutex::new(Some(permit))}));Ok(())
    }
    /// Exact original app actor claims demand once; current actor identity is
    /// derived from kernel/Binder and may never be selected by request bytes.
    pub(super) fn capture(&self,exact:Exact,mut current:impl FnMut(Exact)->bool)->Result<Capture,&'static str>{
        let p=self.rows.get(&exact.key).ok_or("body-demand")?;
        if p.exact!=exact||!p.live()||!current(exact)
            ||p.capture.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_err(){return Err("body-demand");}
        Ok(Capture(p.clone()))
    }
    /// Drain the existing coalesced app wake: exact owner derived from
    /// original OS caller, not caller-supplied token/owner. One current
    /// pending demand is claimed under the same gate; no idle polling.
    pub(super) fn next(&self,owner:Id,mut current:impl FnMut(Exact)->bool)
        ->Result<Option<Capture>,&'static str>{
        if owner==[0;32]{return Err("body-demand");}
        for p in self.rows.values(){
            if p.exact.owner_generation!=owner||!p.live()||!current(p.exact){continue;}
            if p.capture.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok(){
                return Ok(Some(Capture(p.clone())));
            }
        }
        Ok(None)
    }
    /// Recheck exact new-open authority *after* FD hash/capture, with the same
    /// authoritative gate + demand/source table locks. The existing transfer
    /// permit moves directly to Sources; no unbounded queue/extra permit.
    pub(super) fn complete(&mut self,resolved:ResolvedCapture,sources:&mut Sources,
        mut current:impl FnMut(Exact)->bool)->Result<Admission,&'static str>{
        let exact=resolved.ticket.exact();
        let p=self.rows.get(&exact.key).ok_or("body-demand")?;
        if !Arc::ptr_eq(p,&resolved.ticket.0)||!p.live()||!current(exact)||!exact.selector.matches(resolved.fd.body()){
            return Err("body-demand");
        }
        let permit=p.permit.lock().map_err(|_|"body-demand")?.take().ok_or("body-demand")?;
        let ResolvedCapture{fd,ticket}=resolved;
        let admitted=Admission{key:exact.key,owner_generation:exact.owner_generation,body:fd.body()};
        let result=sources.insert(admitted,fd,permit);
        self.rows.remove(&exact.key);drop(ticket);
        result.map(|()|admitted)
    }
    pub(super) fn retire(&mut self,exact:Exact)->Result<(),&'static str>{
        let p=self.rows.get(&exact.key).ok_or("body-demand")?;
        if p.exact!=exact{return Err("body-demand");}
        p.canceled.store(true,Ordering::Release);self.collect();Ok(())
    }
    pub(super) fn retire_generation(&mut self,peer:Id,generation:u64){
        for p in self.rows.values(){if p.exact.key.peer==peer&&p.exact.key.generation==generation{
            p.canceled.store(true,Ordering::Release);}}self.collect();
    }
    pub(super) fn retire_owner(&mut self,owner:Id){
        for p in self.rows.values(){if p.exact.owner_generation==owner{p.canceled.store(true,Ordering::Release);}}self.collect();
    }
    pub(super) fn collect(&mut self){self.rows.retain(|_,p|p.live()||Arc::strong_count(p)>1);}
    /// Only under the real closed-old-new-open gate and both table locks.
    /// A canceled capture still holds an app FD/permit until its terminal drop.
    pub(super) fn no_old_source(&mut self,old:BodyHead,sources:&mut Sources)->bool{
        self.collect();!self.rows.values().any(|p|p.exact.selector.head()==old)&&sources.no_old_source(old)
    }
}
#[cfg(test)]mod tests {
    use super::*;use centeral_sdk::owned_body::BodyScope;use sha2::{Digest,Sha256};
    use std::io::Write;use tokio::sync::Semaphore;
    #[test]fn demand_exact_owner_selector_current_and_terminal_permit(){
        let temp=tempfile::tempdir().unwrap();let path=temp.path().join("opaque");File::create(&path).unwrap().write_all(b"cipher").unwrap();
        let catalog=BodyHead{scope:BodyScope{account:[1;32],resource_incarnation:[2;32]},writer:[3;32],
            revision:1,digest:[4;32],length:249};
        let selector=ChildSelector{catalog,child_key:[5;32]};
        let object=BodyObjectRef{catalog,child_key:selector.child_key,digest:Sha256::digest(b"cipher").into(),length:6};
        let exact=Exact{key:Key{peer:[6;32],generation:7,token:[8;16]},owner_generation:[9;32],selector:Selector::Child(selector)};
        let permits=Arc::new(Semaphore::new(1));let mut pending=Demands::default();let mut sources=Sources::default();
        let permit=||permits.clone().try_acquire_owned().unwrap();
        assert!(pending.begin(exact,permit(),&sources,|_|false).is_err());
        pending.begin(exact,permit(),&sources,|_|true).unwrap();assert_eq!(permits.available_permits(),0);
        assert!(pending.capture(Exact{owner_generation:[10;32],..exact},|_|true).is_err());
        assert!(pending.capture(exact,|_|false).is_err());assert!(pending.next([10;32],|_|true).unwrap().is_none());
        assert!(pending.next(exact.owner_generation,|_|false).unwrap().is_none());
        let ticket=pending.next(exact.owner_generation,|_|true).unwrap().unwrap();
        assert!(pending.next(exact.owner_generation,|_|true).unwrap().is_none());
        assert!(pending.capture(exact,|_|true).is_err());assert!(ticket.live());
        let resolved=ticket.resolve(File::open(&path).unwrap(),SourceBody::Child(object),||true).unwrap();
        pending.retire_generation(exact.key.peer,exact.key.generation+1);assert!(resolved.ticket.live());
        pending.retire_generation(exact.key.peer,exact.key.generation);assert!(!resolved.ticket.live());
        assert!(!pending.no_old_source(catalog,&mut sources));assert_eq!(permits.available_permits(),0);
        assert!(pending.complete(resolved,&mut sources,|_|true).is_err());
        assert!(pending.no_old_source(catalog,&mut sources));assert_eq!(permits.available_permits(),1);
        pending.begin(exact,permit(),&sources,|_|true).unwrap();
        let ticket=pending.capture(exact,|_|true).unwrap();
        let wrong=BodyObjectRef{child_key:[11;32],..object};
        assert!(ticket.resolve(File::open(&path).unwrap(),SourceBody::Child(wrong),||true).is_err());pending.collect();
        pending.begin(exact,permit(),&sources,|_|true).unwrap();let ticket=pending.capture(exact,|_|true).unwrap();
        let resolved=ticket.resolve(File::open(&path).unwrap(),SourceBody::Child(object),||true).unwrap();
        assert!(pending.complete(resolved,&mut sources,|_|false).is_err());pending.collect();
        pending.begin(exact,permit(),&sources,|_|true).unwrap();let ticket=pending.capture(exact,|_|true).unwrap();
        let resolved=ticket.resolve(File::open(&path).unwrap(),SourceBody::Child(object),||true).unwrap();
        let active=pending.complete(resolved,&mut sources,|_|true).unwrap();
        let other_permit=Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        assert!(pending.begin(exact,other_permit,&sources,|_|true).is_err());
        assert!(!pending.no_old_source(catalog,&mut sources));let worker=sources.worker(active).unwrap();
        sources.retire(active).unwrap();assert!(!pending.no_old_source(catalog,&mut sources));
        drop(worker);assert!(pending.no_old_source(catalog,&mut sources));assert_eq!(permits.available_permits(),1);
        let direct=Exact{selector:Selector::Object(object),..exact};
        pending.begin(direct,permit(),&sources,|_|true).unwrap();
        let ticket=pending.next(direct.owner_generation,|_|true).unwrap().unwrap();
        let wrong=BodyObjectRef{digest:[12;32],..object};
        assert!(ticket.resolve(File::open(&path).unwrap(),SourceBody::Child(wrong),||true).is_err());
        assert!(pending.no_old_source(catalog,&mut sources));
    }
}
