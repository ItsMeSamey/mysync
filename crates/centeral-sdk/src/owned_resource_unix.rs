//! One OS-authenticated local ordinary-data role of the existing Provider.
//! No new peer transport, daemon, endpoint manifest or caller app id.
use crate::{Handler,Result,EndpointRetention};
use std::{io,path::Path,sync::Arc};
use tokio::sync::Semaphore;

#[cfg(all(target_os="linux",feature="owned-resource-unix"))]
mod linux {
    use super::*;
    use sha2::{Digest,Sha256};
    use std::{
        fs,path::PathBuf,io::{Read,Write},
        os::unix::{fs::{FileTypeExt,MetadataExt,PermissionsExt},net::UnixStream},
        sync::atomic::{AtomicBool,Ordering},
        time::{Duration,Instant},
    };
    use tokio::{net::UnixListener,task::JoinSet};
    const MAX_OWNED:usize=8;
    const DIALOG_BYTES:u32=(2*crate::conditional_kv::MAX_VALUE_BYTES+8192)as u32;
    const DEADLINE:Duration=Duration::from_secs(62);
    // Retained roles share the existing admission ceiling and byte budget,
    // but cannot occupy every ordinary slot indefinitely.
    const MAX_RETAINED:usize=MAX_OWNED-1;
    #[derive(Clone,Copy,Debug,PartialEq,Eq)]
    pub enum RetainedResourceRole{ControlPortable,FolderHost,ReviewedBrowse}
    impl RetainedResourceRole{
        fn frame_limit(self)->Duration{
            match self{Self::ControlPortable=>Duration::from_secs(40),Self::FolderHost|Self::ReviewedBrowse=>Duration::from_secs(15)}
        }
    }
    #[derive(Debug)]
    enum ConnectionDeadline{
        Finite(Instant),
        Retained{role:RetainedResourceRole,frame:Option<Instant>},
    }
    fn closed()->io::Error{io::Error::new(io::ErrorKind::BrokenPipe,"Original resource exchange closed")}
    impl ConnectionDeadline{
        fn current(&self)->Option<Instant>{
            match self{Self::Finite(at)=>Some(*at),Self::Retained{frame,..}=>*frame}
        }
        fn check(&self,now:Instant)->io::Result<()>{
            if self.current().is_some_and(|at|now>=at){Err(closed())}else{Ok(())}
        }
        fn begin(&mut self,role:RetainedResourceRole,now:Instant)->io::Result<()>{
            self.check(now)?;
            if !matches!(self,Self::Finite(_)){return Err(closed());}
            *self=Self::Retained{role,frame:None};Ok(())
        }
        fn set_frame(&mut self,requested:Option<Instant>,now:Instant)->io::Result<()>{
            self.check(now)?;
            if let Self::Finite(at)=self{
                let Some(requested)=requested else{return Err(closed());};
                if requested<=now{return Err(closed());}
                *at=(*at).min(requested);
                return Ok(());
            }
            let Self::Retained{role,frame}=self else{unreachable!()};
            match requested{
                None=>*frame=None,
                Some(requested)=>{
                    if requested<=now{return Err(closed());}
                    let bounded=requested.min(now+role.frame_limit());
                    *frame=Some(frame.map_or(bounded,|old|old.min(bounded)));
                }
            }
            Ok(())
        }
        fn arm_if_idle(&mut self,now:Instant)->io::Result<()>{
            self.check(now)?;
            if let Self::Retained{role,frame}=self{
                if frame.is_none(){*frame=Some(now+role.frame_limit());}
            }
            Ok(())
        }
    }
    fn file_endpoint_marker(endpoint:&crate::Endpoint)->Arc<str>{
        let mut hash=Sha256::new();
        hash.update(b"centeral.files.pinned-provider.v1\0");
        hash.update(endpoint.port.to_le_bytes());
        hash.update(endpoint.token.as_bytes());
        hash.finalize().iter().map(|byte|format!("{byte:02x}")).collect::<String>().into()
    }


    /// Derived from an already authenticated existing endpoint discovery
    /// record; not a new manifest, grant or public listener. The socket
    /// itself authenticates real kernel peer credentials.
    pub fn socket_path(endpoint:&Path,token:&str)->io::Result<PathBuf>{
        if token.is_empty(){return Err(io::Error::new(io::ErrorKind::InvalidInput,"Resource endpoint unavailable"));}
        let parent=endpoint.parent().ok_or_else(||io::Error::new(io::ErrorKind::InvalidInput,"Resource endpoint unavailable"))?;
        let mut hash=Sha256::new();hash.update(b"MySync owned local resource endpoint v1\0");hash.update(token.as_bytes());
        let digest=hash.finalize();
        let suffix=digest[..12].iter().map(|byte|format!("{byte:02x}")).collect::<String>();
        Ok(parent.join(format!("resource-{suffix}.sock")))
    }

    struct Listener {
        socket:UnixListener,path:PathBuf,dev:u64,inode:u64,
    }
    impl Listener {
        fn bind(path:PathBuf)->io::Result<Self>{
            // No replace, no cleanup of a guessed/stale external path.
            let socket=UnixListener::bind(&path)?;
            let meta=fs::symlink_metadata(&path)?;
            let listener=Self{socket,path,dev:meta.dev(),inode:meta.ino()};
            if !meta.file_type().is_socket(){return Err(io::Error::other("Resource endpoint ownership unavailable"));}
            fs::set_permissions(&listener.path,fs::Permissions::from_mode(0o600))?;
            Ok(listener)
        }
    }
    impl Drop for Listener{
        fn drop(&mut self){
            if fs::symlink_metadata(&self.path).is_ok_and(|m|m.file_type().is_socket()&&m.dev()==self.dev&&m.ino()==self.inode){
                let _=fs::remove_file(&self.path);
            }
        }
    }

    struct Cancellation {open:AtomicBool,socket:UnixStream}
    impl Cancellation{
        fn close(&self){self.open.store(false,Ordering::Release);let _=self.socket.shutdown(std::net::Shutdown::Both);}
    }

    /// Original accepted FD, deadline, common byte budget and endpoint
    /// reservation. Even if the async server future is dropped, an active
    /// blocking handler retains the exact endpoint lock until real return.
    pub struct OwnedResourceConnection {
        stream:UnixStream,stop:Arc<Cancellation>,deadline:ConnectionDeadline,
        retention:EndpointRetention,_budget:tokio::sync::OwnedSemaphorePermit,
        endpoint_marker:Arc<str>,
        retained_slots:Arc<Semaphore>,
        _retained:Option<tokio::sync::OwnedSemaphorePermit>,
    }
    impl OwnedResourceConnection{
        pub fn socket(&self)->&UnixStream{&self.stream}
        pub fn check_live(&self)->io::Result<()>{
            if !self.stop.open.load(Ordering::Acquire){return Err(closed());}
            self.deadline.check(Instant::now())
        }
        /// Only trusted original OS-authenticated provider actors select a
        /// role after common confirmation. No caller deadline is accepted.
        pub fn begin_retained(&mut self,role:RetainedResourceRole)->io::Result<()>{
            self.check_live()?;
            let permit=self.retained_slots.clone().try_acquire_owned().map_err(|_|io::Error::other("Retained resource exchange busy"))?;
            self.deadline.begin(role,Instant::now())?;
            self._retained=Some(permit);Ok(())
        }
        pub fn is_retained(&self)->bool{self._retained.is_some()}
        /// Clear only at a complete frame boundary. An expired frame cannot
        /// be revived, and repeated requested deadlines cannot extend it.
        pub fn set_frame_deadline(&mut self,deadline:Option<Instant>)->io::Result<()>{
            self.check_live()?;self.deadline.set_frame(deadline,Instant::now())
        }
        pub fn io_deadline(&self)->io::Result<Option<Instant>>{self.check_live()?;Ok(self.deadline.current())}
        pub fn start_frame(&mut self)->io::Result<()>{self.check_live()?;self.deadline.arm_if_idle(Instant::now())}
        /// Original endpoint digest and lock retention, never the token or
        /// authority to publish/bind. A transferred service actor owns its
        /// own retention until its actual worker retires.
        pub fn endpoint_marker(&self)->&str{&self.endpoint_marker}
        pub fn retain_endpoint(&self)->EndpointRetention{self.retention.clone()}
        fn remaining(&self)->io::Result<Option<Duration>>{
            let now=Instant::now();self.check_live()?;
            Ok(self.deadline.current().map(|at|at.saturating_duration_since(now).max(Duration::from_millis(1))))
        }
    }
    impl io::Read for OwnedResourceConnection{
        fn read(&mut self,buffer:&mut[u8])->io::Result<usize>{
            self.stream.set_read_timeout(self.remaining()?)?;
            let got=self.stream.read(buffer)?;self.check_live()?;
            if got>0{self.deadline.arm_if_idle(Instant::now())?;}
            Ok(got)
        }
    }
    impl io::Write for OwnedResourceConnection{
        fn write(&mut self,buffer:&[u8])->io::Result<usize>{
            self.check_live()?;
            if !buffer.is_empty(){self.deadline.arm_if_idle(Instant::now())?;}
            self.stream.set_write_timeout(self.remaining()?)?;
            let sent=self.stream.write(buffer)?;self.check_live()?;Ok(sent)
        }
        fn flush(&mut self)->io::Result<()>{self.check_live()?;self.stream.flush()}
    }
    impl Drop for OwnedResourceConnection{fn drop(&mut self){self.stop.close();}}

    pub(crate) struct OwnedResources{
        listener:Option<Listener>,tasks:JoinSet<()>,cancellations:Vec<Arc<Cancellation>>,
        endpoint_marker:Arc<str>,retained_slots:Arc<Semaphore>,
    }
    impl OwnedResources{
        pub(crate) fn bind(endpoint_path:&Path,endpoint:&crate::Endpoint,supported:bool)->Self{
            // Ordinary local data unavailable must not break existing
            // trusted clients on unsupported kernel/path. No security fallback.
            let listener=if supported{socket_path(endpoint_path,&endpoint.token).ok().and_then(|path|Listener::bind(path).ok())}else{None};
            Self{listener,tasks:JoinSet::new(),cancellations:Vec::new(),endpoint_marker:file_endpoint_marker(endpoint),retained_slots:Arc::new(Semaphore::new(MAX_RETAINED))}
        }
        pub(crate) fn len(&self)->usize{self.tasks.len()}
        pub(crate) async fn step<H:Handler>(&mut self,handler:Arc<H>,budget:Arc<Semaphore>,available:usize,retention:EndpointRetention)->Result<()>{
            let can_accept=self.listener.is_some()&&self.tasks.len()<MAX_OWNED&&available>0;
            tokio::select!{
                biased;
                _=self.tasks.join_next(),if !self.tasks.is_empty()=>{
                    self.cancellations.retain(|stop|stop.open.load(Ordering::Acquire));
                },
                accept=async{self.listener.as_ref().expect("enabled").socket.accept().await},if can_accept=>{
                    let (stream,_)=match accept {
                        Ok(value)=>value,
                        Err(error)=>{self.listener.take();return Err(error.into());}
                    };
                    let Ok(permit)=budget.try_acquire_many_owned(DIALOG_BYTES)else{return Ok(());};
                    let stream=stream.into_std()?;
                    stream.set_nonblocking(false)?;
                    let stop=Arc::new(Cancellation{open:AtomicBool::new(true),socket:stream.try_clone()?});
                    self.cancellations.push(stop.clone());
                    let connection=OwnedResourceConnection{stream,stop,deadline:ConnectionDeadline::Finite(Instant::now()+DEADLINE),retention,_budget:permit,endpoint_marker:self.endpoint_marker.clone(),retained_slots:self.retained_slots.clone(),_retained:None};
                    let runtime=tokio::runtime::Handle::current();
                    // The blocking child owns the connection, original
                    // endpoint reservation and byte budget itself. No task
                    // abort can drop its lease prematurely.
                    self.tasks.spawn_blocking(move||{let _=handler.serve_owned_resource(connection,&runtime);});
                },
                _ = std::future::pending::<()>() => unreachable!(),
            }
            Ok(())
        }
        pub(crate) async fn shutdown(&mut self){
            self.listener.take();
            for stop in &self.cancellations{stop.close();}
            // Never abort a blocking owner on graceful Provider shutdown.
            while self.tasks.join_next().await.is_some(){}
            self.cancellations.clear();
        }
    }
    #[cfg(test)]
    mod tests{
        use super::*;
        #[test]
        fn original_retained_deadline_is_bounded_and_cannot_be_revived(){
            let now=Instant::now();
            let mut ordinary=ConnectionDeadline::Finite(now+DEADLINE);
            assert!(ordinary.set_frame(None,now).is_err());
            ordinary.set_frame(Some(now+Duration::from_secs(15)),now).unwrap();
            ordinary.set_frame(Some(now+DEADLINE),now).unwrap();
            assert_eq!(ordinary.current(),Some(now+Duration::from_secs(15)));
            assert!(ordinary.begin(RetainedResourceRole::FolderHost,now).is_ok());
            assert_eq!(ordinary.current(),None);
            let later=now+Duration::from_secs(300);
            assert!(ordinary.check(later).is_ok()); // real retained idle, no total timer
            ordinary.arm_if_idle(later).unwrap();
            let first=later+Duration::from_secs(15);
            assert_eq!(ordinary.current(),Some(first));
            ordinary.set_frame(Some(first+Duration::from_secs(60)),later).unwrap();
            assert_eq!(ordinary.current(),Some(first));
            assert!(ordinary.set_frame(None,first).is_err());
            assert!(ordinary.begin(RetainedResourceRole::ControlPortable,first).is_err());
            assert!(ordinary.check(first).is_err());
            let mut control=ConnectionDeadline::Finite(now+DEADLINE);
            control.begin(RetainedResourceRole::ControlPortable,now).unwrap();
            control.arm_if_idle(now).unwrap();
            assert_eq!(control.current(),Some(now+Duration::from_secs(40)));
            control.set_frame(None,now+Duration::from_secs(1)).unwrap();
            control.arm_if_idle(later).unwrap();
            assert_eq!(control.current(),Some(later+Duration::from_secs(40)));
        }
        #[tokio::test]
        async fn retained_slots_leave_original_ordinary_capacity_and_marker(){
            let slots=Arc::new(Semaphore::new(MAX_RETAINED));
            let directory=tempfile::tempdir().unwrap();
            let reservation=crate::EndpointReservation::reserve(directory.path().join("endpoint.json")).await.unwrap();
            let budget=Arc::new(Semaphore::new(MAX_OWNED*DIALOG_BYTES as usize));
            let endpoint=crate::Endpoint{port:0x1234,token:"owned synthetic marker".into()};
            let marker=file_endpoint_marker(&endpoint);
            assert_eq!(marker.as_ref(),"46d9af8d16ee9329f71b7808777d9ac75ec6e84f45a3d9244e05927bf8a5ad53");
            let mut connections=Vec::new();
            for index in 0..MAX_OWNED{
                let (stream,other)=UnixStream::pair().unwrap();
                let stop=Arc::new(Cancellation{open:AtomicBool::new(true),socket:stream.try_clone().unwrap()});
                let mut connection=OwnedResourceConnection{stream,stop,deadline:ConnectionDeadline::Finite(Instant::now()+DEADLINE),
                    retention:reservation.retain(),_budget:budget.clone().try_acquire_many_owned(DIALOG_BYTES).unwrap(),
                    endpoint_marker:marker.clone(),retained_slots:slots.clone(),_retained:None};
                assert_eq!(connection.endpoint_marker(),marker.as_ref());
                if index<MAX_RETAINED{connection.begin_retained(RetainedResourceRole::FolderHost).unwrap();}
                else{assert!(connection.begin_retained(RetainedResourceRole::FolderHost).is_err());assert!(!connection.is_retained());}
                connections.push((connection,other));
            }
            assert_eq!(slots.available_permits(),0);
            let (first,_)=connections.remove(0);drop(first);
            assert_eq!(slots.available_permits(),1);
            connections.last_mut().unwrap().0.begin_retained(RetainedResourceRole::ControlPortable).unwrap();
            assert_eq!(slots.available_permits(),0);
            assert_ne!(file_endpoint_marker(&crate::Endpoint{port:0x1235,token:endpoint.token.clone()}),marker);
        }
    }
    impl Drop for OwnedResources{
        fn drop(&mut self){
            for stop in &self.cancellations{stop.close();}
            // JoinSet drop may abort an unstarted child; a running child
            // still retains its reservation and closed socket until return.
        }
    }
}

#[cfg(all(target_os="linux",feature="owned-resource-unix"))]
pub use linux::{OwnedResourceConnection,RetainedResourceRole,socket_path};
#[cfg(all(target_os="linux",feature="owned-resource-unix"))]
pub(crate) use linux::OwnedResources;

#[cfg(not(all(target_os="linux",feature="owned-resource-unix")))]
pub(crate) struct OwnedResources;
#[cfg(not(all(target_os="linux",feature="owned-resource-unix")))]
impl OwnedResources{
    pub(crate) fn bind(_: &Path,_:&crate::Endpoint,_:bool)->Self{Self}
    pub(crate) fn len(&self)->usize{0}
    pub(crate) async fn step<H:Handler>(&mut self,_:Arc<H>,_:Arc<Semaphore>,_:usize,_:EndpointRetention)->Result<()>{
        std::future::pending().await
    }
    pub(crate) async fn shutdown(&mut self){}
}
