//! Exact original local desktop socket/process retirement shared by typed
//! provider roles. The epoll handle observes terminal readiness only.
use rustix::event::{epoll,poll,PollFd,PollFlags,Timespec};
use std::{io,os::{fd::OwnedFd,unix::net::UnixStream}};
use tokio::io::{Interest,unix::AsyncFd};
pub(super) fn retired()->io::Error{
    io::Error::new(io::ErrorKind::PermissionDenied,"Original application executable retired")
}
/// One original kernel retirement monitor. Only terminal events are
/// registered. A one-shot request's legitimate SHUT_WR is not retirement.
pub struct RetirementMonitor{fd:AsyncFd<OwnedFd>,reason:&'static str}
impl RetirementMonitor{
    pub(super) fn new(socket:&UnixStream,pidfd:&OwnedFd,retained:bool)->io::Result<Self>{
        Self::new_original(socket,Some(pidfd),retained,"Original application executable retired")
    }
    pub(super) fn new_socket(socket:&UnixStream,retained:bool)->io::Result<Self>{
        Self::new_original(socket,None,retained,"Original mobile resource owner retired")
    }
    fn new_original(socket:&UnixStream,pidfd:Option<&OwnedFd>,retained:bool,reason:&'static str)->io::Result<Self>{
        let fd=epoll::create(epoll::CreateFlags::CLOEXEC)?;
        if let Some(pidfd)=pidfd{
            epoll::add(&fd,pidfd,epoll::EventData::new_u64(1),epoll::EventFlags::IN)?;
        }
        let mut events=epoll::EventFlags::HUP|epoll::EventFlags::ERR;
        if retained{events|=epoll::EventFlags::RDHUP;}
        epoll::add(&fd,socket,epoll::EventData::new_u64(2),events)?;
        Ok(Self{fd:AsyncFd::with_interest(fd,Interest::READABLE)?,reason})
    }
    fn retired(&self)->io::Error{io::Error::new(io::ErrorKind::PermissionDenied,self.reason)}
    pub(super) fn check_live(&self)->io::Result<()>{
        let mut watched=[PollFd::new(self.fd.get_ref(),PollFlags::IN)];
        match poll(&mut watched,Some(&Timespec{tv_sec:0,tv_nsec:0})){
            Ok(0)=>Ok(()),_=>Err(self.retired()),
        }
    }
    pub(super) async fn wait(&self)->io::Result<()>{
        // Every registered readiness is terminal; never drain a terminal
        // event or rearm a dead original. No socket data are consumed here.
        let _ready=self.fd.readable().await?;
        Err(self.retired())
    }
}


#[cfg(all(test,target_os="linux",feature="desktop-owned-data"))]
mod tests{
    use super::*;
    use std::{io::Write,time::Duration,process::Command};
    #[tokio::test]
    async fn retirement_monitor_preserves_oneshot_half_close_and_detects_full_close(){
        let (mut client,server)=UnixStream::pair().unwrap();
        let peer=nix::sys::socket::getsockopt(&server,nix::sys::socket::sockopt::PeerPidfd).unwrap();
        let one=RetirementMonitor::new(&server,&peer,false).unwrap();
        let retained=RetirementMonitor::new(&server,&peer,true).unwrap();
        client.write_all(b"owned").unwrap();
        assert!(one.check_live().is_ok());assert!(retained.check_live().is_ok());
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(one.check_live().is_ok());
        assert!(tokio::time::timeout(Duration::from_secs(1),retained.wait()).await.unwrap().is_err());
        assert!(retained.check_live().is_err());
        drop(client);
        assert!(tokio::time::timeout(Duration::from_secs(1),one.wait()).await.unwrap().is_err());
        assert!(one.check_live().is_err());
    }

    #[tokio::test]
    async fn original_process_death_wakes_monitor_even_when_socket_stays_open(){
        let (mut client,server)=UnixStream::pair().unwrap();
        let mut child=Command::new("/usr/bin/sleep").arg("0.1").spawn().unwrap();
        let pid=rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
        // Independent owned pidfd fixture: actual production obtains this
        // fd from the connected peer's SO_PEERPIDFD, tested separately.
        let pidfd=rustix::process::pidfd_open(pid,rustix::process::PidfdFlags::empty()).unwrap();
        let monitor=RetirementMonitor::new(&server,&pidfd,false).unwrap();
        let result=tokio::time::timeout(Duration::from_secs(2),monitor.wait()).await;
        let status=child.wait().unwrap();
        assert!(status.success());
        assert!(result.unwrap().is_err());
        assert!(monitor.check_live().is_err());
        // This socket is still usable: process readiness, not socket EOF,
        // retired the original monitor.
        client.write_all(b"still connected").unwrap();
    }
}
