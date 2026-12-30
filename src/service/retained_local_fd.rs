//! The single native-owned installed-service PFD transport. Only an actual
//! platform FD handoff may construct it. No listener, path, endpoint token,
//! second payload buffer or per-frame JNI array. Platform owner checks remain
//! mandatory at the actual typed admission boundary.
use super::desktop_resource_retirement::RetirementMonitor;
use centeral_sdk::resource_deadline::{ConnectionDeadline,RetainedResourceRole,closed};
use std::{io::{self,Read,Write},net::Shutdown,os::unix::net::UnixStream,
    sync::{Arc,Weak,atomic::{AtomicBool,Ordering}},time::{Duration,Instant}};

pub struct LocalFdRetirement{live:AtomicBool,socket:Weak<UnixStream>}
impl LocalFdRetirement{
    pub fn retire(&self){
        self.live.store(false,Ordering::Release);
        if let Some(socket)=self.socket.upgrade(){let _=socket.shutdown(Shutdown::Both);}
    }
    pub fn is_live(&self)->bool{self.live.load(Ordering::Acquire)}
}
/// Original single descriptor. The token registry holds only a weak socket
/// reference, so cancellation cannot keep an already returned FD alive.
pub struct RetainedLocalFd{
    socket:Arc<UnixStream>,retirement:Arc<LocalFdRetirement>,
    monitor:RetirementMonitor,deadline:ConnectionDeadline,retained:bool,
}
impl RetainedLocalFd{
    pub fn new(socket:UnixStream)->io::Result<Self>{
        use rustix::net::{AddressFamily,SocketType,sockopt};
        if sockopt::socket_domain(&socket)?!=AddressFamily::UNIX||sockopt::socket_type(&socket)?!=SocketType::STREAM{
            return Err(io::Error::new(io::ErrorKind::InvalidInput,"Original installed resource descriptor not a Unix stream"));
        }
        socket.set_nonblocking(false)?;
        let socket=Arc::new(socket);
        let monitor=RetirementMonitor::new_socket(&socket,false)?;
        let retirement=Arc::new(LocalFdRetirement{live:AtomicBool::new(true),socket:Arc::downgrade(&socket)});
        Ok(Self{socket,retirement,monitor,deadline:ConnectionDeadline::Finite(Instant::now()+Duration::from_secs(62)),retained:false})
    }
    pub fn retirement(&self)->Arc<LocalFdRetirement>{self.retirement.clone()}
    pub fn check_live(&self)->io::Result<()>{
        if !self.retirement.is_live(){return Err(closed());}
        self.deadline.check(Instant::now())?;
        self.monitor.check_live()
    }
    /// Only the exact verified installed descriptor's post-confirmation mode
    /// selects this once. No caller-controlled idle/absolute lifetime.
    pub fn begin_retained(&mut self,role:RetainedResourceRole)->io::Result<()>{
        self.check_live()?;
        if self.retained{return Err(closed());}
        let monitor=RetirementMonitor::new_socket(&self.socket,true)?;
        self.deadline.begin(role,Instant::now())?;
        self.monitor=monitor;self.retained=true;self.check_live()
    }
    pub fn is_retained(&self)->bool{self.retained}
    pub fn set_frame_deadline(&mut self,deadline:Option<Instant>)->io::Result<()>{
        self.check_live()?;self.deadline.set_frame(deadline,Instant::now())
    }
    pub fn retirement_signal(&self)->io::Result<impl std::future::Future<Output=io::Result<()>>+'_>{
        self.check_live()?;Ok(self.monitor.wait())
    }
    fn remaining(&self)->io::Result<Option<Duration>>{
        self.check_live()?;
        Ok(self.deadline.current().map(|at|at.saturating_duration_since(Instant::now()).max(Duration::from_millis(1))))
    }
}
impl Read for RetainedLocalFd{
    fn read(&mut self,buffer:&mut[u8])->io::Result<usize>{
        if buffer.is_empty(){return Ok(0);}
        self.socket.set_read_timeout(self.remaining()?)?;
        let got=(&*self.socket).read(buffer)?;
        self.check_live()?;
        if got>0{self.deadline.arm_if_idle(Instant::now())?;}
        Ok(got)
    }
}
impl Write for RetainedLocalFd{
    fn write(&mut self,buffer:&[u8])->io::Result<usize>{
        self.check_live()?;
        if !buffer.is_empty(){self.deadline.arm_if_idle(Instant::now())?;}
        self.socket.set_write_timeout(self.remaining()?)?;
        let sent=(&*self.socket).write(buffer)?;
        self.check_live()?;Ok(sent)
    }
    fn flush(&mut self)->io::Result<()>{self.check_live()?;(&*self.socket).flush()}
}
impl Drop for RetainedLocalFd{fn drop(&mut self){self.retirement.retire();}}

/// Post-authenticated keyboard byte stream using the exact original Unix
/// descriptor. Readiness owns a second reference, not a second descriptor.
/// The original finite frame deadline governs admission only; the existing
/// raw keyboard actor owns its bounded Ready/accept/pump and lease lifetime.
pub struct RetainedLocalFdDuplex {
    original:RetainedLocalFd,
    socket:tokio::io::unix::AsyncFd<SameFd>,
}
struct SameFd(Arc<UnixStream>);
impl std::os::fd::AsRawFd for SameFd{
    fn as_raw_fd(&self)->std::os::fd::RawFd{
        std::os::fd::AsRawFd::as_raw_fd(self.0.as_ref())
    }
}
impl RetainedLocalFd{
    /// Only the verified internal keyboard Ready owner may call this once
    /// after its exact in-band proof was transferred. A retained framed role
    /// cannot be converted. Keep the original HUP-only monitor: raw TLS and
    /// byte-stream half-close must not retire a delayed reverse-direction reply.
    pub fn into_keyboard_duplex(self)->io::Result<RetainedLocalFdDuplex>{
        self.check_live()?;
        if self.retained{return Err(closed());}
        self.socket.set_nonblocking(true)?;
        self.socket.set_read_timeout(None)?;
        self.socket.set_write_timeout(None)?;
        let socket=tokio::io::unix::AsyncFd::new(SameFd(self.socket.clone()))?;
        self.check_live()?;
        Ok(RetainedLocalFdDuplex{original:self,socket})
    }
}
impl RetainedLocalFdDuplex{
    pub fn check_live(&self)->io::Result<()>{
        if !self.original.retirement.is_live(){return Err(closed());}
        self.original.monitor.check_live()
    }
}
impl tokio::io::AsyncRead for RetainedLocalFdDuplex{
    fn poll_read(self:std::pin::Pin<&mut Self>,cx:&mut std::task::Context<'_>,
        buffer:&mut tokio::io::ReadBuf<'_>)->std::task::Poll<io::Result<()>>{
        use std::task::{Poll,ready};
        let this=self.get_mut();
        this.check_live()?;
        if buffer.remaining()==0{return Poll::Ready(Ok(()));}
        loop{
            let mut readiness=ready!(this.socket.poll_read_ready(cx))?;
            this.check_live()?;
            match readiness.try_io(|socket|{
                let mut stream=socket.get_ref().0.as_ref();
                stream.read(buffer.initialize_unfilled())
            }){
                Ok(result)=>{
                    let got=result?;
                    this.check_live()?;
                    buffer.advance(got);
                    return Poll::Ready(Ok(()));
                }
                Err(_)=>continue,
            }
        }
    }
}
impl tokio::io::AsyncWrite for RetainedLocalFdDuplex{
    fn poll_write(self:std::pin::Pin<&mut Self>,cx:&mut std::task::Context<'_>,buffer:&[u8])
        ->std::task::Poll<io::Result<usize>>{
        use std::task::{Poll,ready};
        let this=self.get_mut();
        this.check_live()?;
        if buffer.is_empty(){return Poll::Ready(Ok(0));}
        loop{
            let mut readiness=ready!(this.socket.poll_write_ready(cx))?;
            this.check_live()?;
            match readiness.try_io(|socket|{
                let mut stream=socket.get_ref().0.as_ref();
                stream.write(buffer)
            }){
                Ok(result)=>{let sent=result?;this.check_live()?;return Poll::Ready(Ok(sent));}
                Err(_)=>continue,
            }
        }
    }
    fn poll_flush(self:std::pin::Pin<&mut Self>,_:&mut std::task::Context<'_>)
        ->std::task::Poll<io::Result<()>>{
        std::task::Poll::Ready(self.check_live())
    }
    fn poll_shutdown(self:std::pin::Pin<&mut Self>,_:&mut std::task::Context<'_>)
        ->std::task::Poll<io::Result<()>>{
        self.check_live()?;
        std::task::Poll::Ready(self.original.socket.shutdown(Shutdown::Write))
    }
}


#[cfg(test)]
mod tests{
    use super::*;
    #[tokio::test]
    async fn keyboard_adoption_retains_original_and_true_raw_half_close(){
        use tokio::io::{AsyncReadExt,AsyncWriteExt};
        use std::os::fd::AsRawFd;
        let(client,server)=UnixStream::pair().unwrap();
        let fd=server.as_raw_fd();
        let original=RetainedLocalFd::new(server).unwrap();
        let token=original.retirement();
        let mut duplex=original.into_keyboard_duplex().unwrap();
        assert_eq!(duplex.original.socket.as_raw_fd(),fd);
        assert_eq!(duplex.socket.get_ref().0.as_raw_fd(),fd);
        client.set_nonblocking(true).unwrap();
        let mut client=tokio::net::UnixStream::from_std(client).unwrap();
        client.write_all(b"owned").await.unwrap();client.shutdown().await.unwrap();
        let mut bytes=Vec::new();
        duplex.read_to_end(&mut bytes).await.unwrap();assert_eq!(bytes,b"owned");
        duplex.check_live().unwrap();
        duplex.write_all(b"delayed").await.unwrap();duplex.shutdown().await.unwrap();
        let mut reply=[0;7];client.read_exact(&mut reply).await.unwrap();assert_eq!(&reply,b"delayed");
        drop(duplex);assert!(!token.is_live());
        let(_client,server)=UnixStream::pair().unwrap();
        let original=RetainedLocalFd::new(server).unwrap();let token=original.retirement();
        let mut duplex=original.into_keyboard_duplex().unwrap();
        let reading=tokio::spawn(async move{let mut byte=[0];duplex.read(&mut byte).await});
        token.retire();
        assert!(tokio::time::timeout(Duration::from_secs(1),reading).await.unwrap().unwrap().is_err());
        let(_client,server)=UnixStream::pair().unwrap();
        let mut framed=RetainedLocalFd::new(server).unwrap();framed.begin_retained(RetainedResourceRole::ControlPortable).unwrap();
        assert!(framed.into_keyboard_duplex().is_err());
    }

    #[tokio::test]
    async fn exact_single_fd_half_close_roles_and_original_retirement(){
        let(mut client,server)=UnixStream::pair().unwrap();
        let mut original=RetainedLocalFd::new(server).unwrap();
        client.write_all(b"x").unwrap();client.shutdown(Shutdown::Write).unwrap();
        let mut byte=[0;1];original.read_exact(&mut byte).unwrap();assert_eq!(byte,[b'x']);
        assert_eq!(original.read(&mut byte).unwrap(),0);
        original.write_all(b"y").unwrap();client.read_exact(&mut byte).unwrap();assert_eq!(byte,[b'y']);
        assert!(original.check_live().is_ok());
        drop(client);assert!(tokio::time::timeout(Duration::from_secs(1),original.retirement_signal().unwrap()).await.unwrap().is_err());
        let(client,server)=UnixStream::pair().unwrap();
        let mut retained=RetainedLocalFd::new(server).unwrap();
        retained.begin_retained(RetainedResourceRole::FolderHost).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(1),retained.retirement_signal().unwrap()).await.unwrap().is_err());
        let(_client,server)=UnixStream::pair().unwrap();
        let mut retained=RetainedLocalFd::new(server).unwrap();
        retained.begin_retained(RetainedResourceRole::ControlPortable).unwrap();
        let token=retained.retirement();
        let task=tokio::task::spawn_blocking(move||{
            let mut b=[0;1];retained.read(&mut b)
        });
        token.retire();
        assert!(tokio::time::timeout(Duration::from_secs(1),task).await.unwrap().unwrap().is_err());
        assert!(!token.is_live());
    }
}
