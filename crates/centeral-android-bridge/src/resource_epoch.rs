//! Lifetime of the exact original installed mobile Provider generation.
//! A retired owner never revives even if the same account/endpoint returns.
//! No idle worker or periodic polling; retire shuts down only the active
//! original specialized FDs.
use std::sync::atomic::{AtomicBool,Ordering};
#[cfg(any(target_os="linux",target_os="android"))]
use std::sync::{Arc,Mutex,Weak};
#[cfg(any(target_os="linux",target_os="android"))]
use centeral::service::LocalFdRetirement;

pub(super) struct ResourceEpochLease{
    live:AtomicBool,
    retired:tokio::sync::Notify,
    #[cfg(any(target_os="linux",target_os="android"))]
    original_fds:Mutex<Vec<Weak<LocalFdRetirement>>>,
}
impl ResourceEpochLease{
    pub(super) fn new()->Self{
        Self{live:AtomicBool::new(true),retired:tokio::sync::Notify::new(),#[cfg(any(target_os="linux",target_os="android"))]original_fds:Mutex::new(Vec::new())}
    }
    pub(super) fn is_live(&self)->bool{self.live.load(Ordering::Acquire)}
    pub(super) fn retire(&self){
        if !self.live.swap(false,Ordering::AcqRel){return;}
        self.retired.notify_waiters();
        #[cfg(any(target_os="linux",target_os="android"))]
        {
            let active=std::mem::take(&mut *self.original_fds.lock().unwrap_or_else(|e|e.into_inner()));
            for original in active.into_iter().filter_map(|weak|weak.upgrade()){original.retire();}
        }
    }
    pub(super) async fn wait_retired(&self){
        let notified=self.retired.notified();tokio::pin!(notified);notified.as_mut().enable();
        if !self.is_live(){return;}
        notified.await;
    }
    #[cfg(any(target_os="linux",target_os="android"))]
    pub(super) fn register_fd(&self,original:&Arc<LocalFdRetirement>)->Result<(),String>{
        // Independent of the ordinary eight short ORE2 slots; native bound
        // is defense in depth over the Kotlin specialized per-role limits.
        const MAX_SPECIALIZED_FDS:usize=16;
        let mut active=self.original_fds.lock().map_err(|_|"Original mobile resource registry unavailable")?;
        if !self.is_live()||!original.is_live(){return Err("Original mobile resource owner retired".into());}
        active.retain(|weak|weak.strong_count()!=0);
        if active.len()>=MAX_SPECIALIZED_FDS{return Err("Original mobile specialized resource slots busy".into());}
        active.push(Arc::downgrade(original));
        // A racing retire marks false before acquiring this same registry;
        // it will shut down the just-inserted original, never its successor.
        if !self.is_live(){return Err("Original mobile resource owner retired".into());}
        Ok(())
    }
}
#[cfg(all(test,any(target_os="linux",target_os="android")))]
mod tests{
    use super::*;
    use centeral::service::RetainedLocalFd;
    use std::{os::unix::net::UnixStream,time::Duration};
    #[tokio::test]
    async fn original_epoch_retirement_wakes_only_original_socket(){
        let epoch=ResourceEpochLease::new();
        let successor=ResourceEpochLease::new();
        let (_peer,a)=UnixStream::pair().unwrap();let (_peer2,b)=UnixStream::pair().unwrap();
        let original=RetainedLocalFd::new(a).unwrap();let other=RetainedLocalFd::new(b).unwrap();
        epoch.register_fd(&original.retirement()).unwrap();successor.register_fd(&other.retirement()).unwrap();
        let waiting=epoch.wait_retired();tokio::pin!(waiting);
        assert!(tokio::time::timeout(Duration::from_millis(1),&mut waiting).await.is_err());
        epoch.retire();
        assert!(tokio::time::timeout(Duration::from_secs(1),waiting).await.is_ok());
        assert!(tokio::time::timeout(Duration::from_millis(1),successor.wait_retired()).await.is_err());
        assert!(!epoch.is_live());assert!(original.check_live().is_err());assert!(other.check_live().is_ok());
        assert!(epoch.register_fd(&other.retirement()).is_err());
        assert!(tokio::time::timeout(Duration::from_secs(1),other.retirement_signal().unwrap()).await.is_err());
        successor.retire();assert!(other.check_live().is_err());
    }
}
