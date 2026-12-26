//! Volatile, bounded, read-only own-device status invalidation.
//! SPDX-License-Identifier: GPL-3.0-only
use super::ServiceState;
use centeral_sdk::protocol::DeviceRecord;
use tokio::sync::{Semaphore,watch};
use std::time::Duration;

const MAX_WAITERS: usize = 8;
// Copy only fields actually presented by the native read-only view.
// Last-seen persistence does not invalidate this compact roster.
#[derive(PartialEq, Eq)]
struct Row { id:String,name:String,platform:String,current:bool,revoked:bool }
impl Row{
    fn new(d:&DeviceRecord)->Self{Self{id:d.id.clone(),name:d.name.clone(),platform:d.platform.clone(),current:d.current,revoked:d.revoked}}
    fn matches(&self,d:&DeviceRecord)->bool{
        self.id==d.id&&self.name==d.name&&self.platform==d.platform&&self.current==d.current&&self.revoked==d.revoked
    }
}
struct Revision {
    value: u64,
    owner_value: u64,
    // Compare exact committed presentation identity/roster, not a lossy hash
    // or all application payloads. This is not serializable ServiceState.
    owner: String,
    device: String,
    devices: Vec<Row>,
}
pub(super) struct DesktopStatus{
    revision: watch::Sender<Revision>,
    waiters: Semaphore,
}
impl DesktopStatus{
    pub(super) fn new(state:&ServiceState)->Self{
        let (revision,rx)=watch::channel(Revision{
            value:1,owner_value:1,owner:state.local_public_key.clone(),
            device:state.current_device_id.clone(),devices:state.devices.iter().map(Row::new).collect(),
        });
        drop(rx);
        Self{revision,waiters:Semaphore::new(MAX_WAITERS)}
    }
    pub(super) fn committed(&self,state:&ServiceState){
        self.revision.send_if_modified(|v|{
            let owner_changed=v.owner!=state.local_public_key||v.device!=state.current_device_id;
            if !owner_changed&&v.devices.len()==state.devices.len()
                &&v.devices.iter().zip(&state.devices).all(|(a,b)|a.matches(b)){
                return false
            }
            // No serialization, disk write or event queue append. Clone only
            // on actual changed committed roster, not on unrelated persists.
            if owner_changed{v.owner_value=v.owner_value.saturating_add(1);}
            v.owner.clone_from(&state.local_public_key);
            v.device.clone_from(&state.current_device_id);
            v.devices=state.devices.iter().map(Row::new).collect();
            v.value=v.value.saturating_add(1);
            true
        });
    }
    pub(super) fn route_changed(&self){
        self.revision.send_modify(|v|v.value=v.value.saturating_add(1));
    }
    pub(super) async fn wait(&self,after:Option<u64>,timeout_ms:u64)->Option<(u64,u64)>{
        let mut rx=self.revision.subscribe();
        let initial={
            let v=rx.borrow_and_update();(v.value,v.owner_value)
        };
        if initial.0==u64::MAX||initial.1==u64::MAX{return None}
        if after!=Some(initial.0)||timeout_ms==0{return Some(initial)}
        let _permit=self.waiters.try_acquire().ok()?;
        let deadline=tokio::time::Instant::now()+Duration::from_millis(timeout_ms.min(30_000));
        loop{
            let current=match tokio::time::timeout_at(deadline,rx.changed()).await{
                Err(_)=>{let v=rx.borrow();let current=(v.value,v.owner_value);return (current.0!=u64::MAX&&current.1!=u64::MAX).then_some(current)}
                Ok(Err(_))=>return None,
                Ok(Ok(()))=>{let v=rx.borrow_and_update();(v.value,v.owner_value)}
            };
            if current.0==u64::MAX||current.1==u64::MAX{return None}
            if current!=initial{return Some(current)}
        }
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[tokio::test]
    async fn desktop_status_revision_is_volatile_exact_and_no_lost_wakeup(){
        let mut state=ServiceState::default();
        state.local_public_key="fixture-owner-a".into();
        state.current_device_id="fixture-device-a".into();
        state.devices.push(DeviceRecord{id:"fixture-device-a".into(),name:"Original".into(),platform:"test".into(),added_at:1,last_seen_at:1,current:true,revoked:false});
        let observer=DesktopStatus::new(&state);
        let a=observer.wait(None,0).await.unwrap();
        state.devices[0].last_seen_at=2;
        observer.committed(&state);
        assert_eq!(observer.wait(Some(a.0),1).await,Some(a));
        state.devices[0].name="Renamed".into();
        observer.committed(&state);
        let renamed=observer.wait(Some(a.0),30000).await.unwrap();
        assert_ne!(renamed.0,a.0);
        assert_eq!(renamed.1,a.1);
        state.local_public_key="fixture-owner-b".into();
        observer.committed(&state);
        state.local_public_key="fixture-owner-a".into();
        observer.committed(&state);
        let b=observer.wait(Some(renamed.0),30000).await.unwrap();
        assert_ne!(renamed,b);
        assert_eq!(b,(renamed.0+2,renamed.1+2));
        observer.route_changed();
        let c=observer.wait(Some(b.0),30000).await.unwrap();
        assert_ne!(b.0,c.0);
        assert_eq!(b.1,c.1);
        // Volatile notifications cannot add app registrations or queued events.
        assert!(state.apps.is_empty()&&state.events.is_empty());
    }
    #[tokio::test]
    async fn desktop_status_wait_capacity_and_cancellation_release(){
        let observer=DesktopStatus::new(&ServiceState::default());
        let revision=observer.wait(None,0).await.unwrap();
        let mut pending=Vec::new();
        for _ in 0..MAX_WAITERS{
            let mut waiter=Box::pin(observer.wait(Some(revision.0),30000));
            assert!(tokio::time::timeout(Duration::from_millis(1),&mut waiter).await.is_err());
            pending.push(waiter);
        }
        assert_eq!(observer.wait(Some(revision.0),30000).await,None);
        pending.pop();
        let mut waiter=Box::pin(observer.wait(Some(revision.0),30000));
        assert!(tokio::time::timeout(Duration::from_millis(1),&mut waiter).await.is_err());
        observer.route_changed();
        assert_ne!(waiter.await,Some(revision));
        drop(pending);
        assert_eq!(observer.waiters.available_permits(),MAX_WAITERS);
    }
}
