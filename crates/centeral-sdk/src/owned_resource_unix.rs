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
        stream:UnixStream,stop:Arc<Cancellation>,deadline:Instant,
        _retention:EndpointRetention,_budget:tokio::sync::OwnedSemaphorePermit,
    }
    impl OwnedResourceConnection{
        pub fn socket(&self)->&UnixStream{&self.stream}
        pub fn check_live(&self)->io::Result<()>{
            if self.stop.open.load(Ordering::Acquire)&&Instant::now()<self.deadline{Ok(())}
            else{Err(io::Error::new(io::ErrorKind::BrokenPipe,"Original resource exchange closed"))}
        }
        fn remaining(&self)->io::Result<Duration>{
            self.check_live()?;
            Ok(self.deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1)))
        }
    }
    impl io::Read for OwnedResourceConnection{
        fn read(&mut self,buffer:&mut[u8])->io::Result<usize>{
            self.stream.set_read_timeout(Some(self.remaining()?))?;
            let got=self.stream.read(buffer)?;self.check_live()?;Ok(got)
        }
    }
    impl io::Write for OwnedResourceConnection{
        fn write(&mut self,buffer:&[u8])->io::Result<usize>{
            self.stream.set_write_timeout(Some(self.remaining()?))?;
            let sent=self.stream.write(buffer)?;self.check_live()?;Ok(sent)
        }
        fn flush(&mut self)->io::Result<()>{self.check_live()?;self.stream.flush()}
    }
    impl Drop for OwnedResourceConnection{fn drop(&mut self){self.stop.close();}}

    pub(crate) struct OwnedResources{
        listener:Option<Listener>,tasks:JoinSet<()>,cancellations:Vec<Arc<Cancellation>>,
    }
    impl OwnedResources{
        pub(crate) fn bind(endpoint:&Path,token:&str,supported:bool)->Self{
            // Ordinary local data unavailable must not break existing
            // trusted clients on unsupported kernel/path. No security fallback.
            let listener=if supported{socket_path(endpoint,token).ok().and_then(|path|Listener::bind(path).ok())}else{None};
            Self{listener,tasks:JoinSet::new(),cancellations:Vec::new()}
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
                    let connection=OwnedResourceConnection{stream,stop,deadline:Instant::now()+DEADLINE,_retention:retention,_budget:permit};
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
    impl Drop for OwnedResources{
        fn drop(&mut self){
            for stop in &self.cancellations{stop.close();}
            // JoinSet drop may abort an unstarted child; a running child
            // still retains its reservation and closed socket until return.
        }
    }
}

#[cfg(all(target_os="linux",feature="owned-resource-unix"))]
pub use linux::{OwnedResourceConnection,socket_path};
#[cfg(all(target_os="linux",feature="owned-resource-unix"))]
pub(crate) use linux::OwnedResources;

#[cfg(not(all(target_os="linux",feature="owned-resource-unix")))]
pub(crate) struct OwnedResources;
#[cfg(not(all(target_os="linux",feature="owned-resource-unix")))]
impl OwnedResources{
    pub(crate) fn bind(_: &Path,_:&str,_:bool)->Self{Self}
    pub(crate) fn len(&self)->usize{0}
    pub(crate) async fn step<H:Handler>(&mut self,_:Arc<H>,_:Arc<Semaphore>,_:usize,_:EndpointRetention)->Result<()>{
        std::future::pending().await
    }
    pub(crate) async fn shutdown(&mut self){}
}
