//! Exact prevalidated owned-head commit under original service state lock.
//! No authority is granted here: caller must hold real local/remote typed
//! admission, exact current resource generation and roster through commit.
//! No transport or wake is emitted; only Durable/RecoveredDurable may trigger a new coalesced wake.
use super::*;
use centeral_sdk::owned_body::{BodyScope,BodyHead,Id};
use owned_body_heads::Publish;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum Commit{Unchanged,Durable,RecoveredDurable,VisibleUncertain}

pub(super) fn commit_exact_prevalidated(service:&CenteralService,state:&mut ServiceState,
    scope:BodyScope,writer:Id,roster:&BTreeSet<Id>,head:BodyHead)->Result<Commit,String>{
    let was_activated=state.owned_body_format_activated;
    match state.publish_owned_body_head(scope,writer,roster,head)?{
        Publish::Unchanged=>{
            // Exact stable no-op: no rewrite, no additional directory sync if
            // already confirmed. An uncertain prior rename can be confirmed
            // by the original directory barrier, not a new revision/replay.
            if service.resource_inventory_durability.confirmed(){return Ok(Commit::Unchanged);}
            if sync_service_state_directory(&service.base_path).is_ok(){
                service.resource_inventory_durability.directory_only();
            }
            Ok(if service.resource_inventory_durability.confirmed(){Commit::RecoveredDurable}else{Commit::VisibleUncertain})
        }
        Publish::Changed{previous}=>match service.persist_resource_registry(state){
            Ok(ResourceRegistryCommit::Durable)=>Ok(Commit::Durable),
            Ok(ResourceRegistryCommit::VisibleUncertain(_))=>Ok(Commit::VisibleUncertain),
            Err(error)=>{
                // Real underlying Err is a pre-replace failure; do not use
                // this rollback for visible uncertainty after rename.
                state.owned_body_heads.rollback_exact(head,previous)
                    .map_err(|_|"Owned current head rollback invariant")?;
                state.owned_body_format_activated=was_activated;
                Err(error)
            }
        }
    }
}

#[cfg(target_os="linux")]
#[tokio::test]
async fn owned_head_actual_commit_noop_precommit_rollback_and_visible_uncertainty(){
    use std::os::unix::fs::PermissionsExt;
    let dir=tempfile::tempdir().unwrap();
    let key=[0x5b;32];
    let service=CenteralService::open_with_state_key(dir.path().to_path_buf(),Some(key)).unwrap();
    let account=[0x6c;32];
    service.set_local_public_key(hex::encode(account)).await.unwrap();
    let scope=BodyScope{account,resource_incarnation:[0x44;32]};
    let writer=[0x55;32];let roster=BTreeSet::from([writer]);
    let mut state=service.state.lock().await;
    let first=BodyHead{scope,writer,revision:1,digest:[0x77;32],length:64};
    let path=state_path(dir.path());
    let before=std::fs::read(&path).unwrap();
    // Genuine pre-replace failure: destination is a directory. Retain actual
    // original synthetic registry under exact sibling and restore immediately.
    let saved=path.with_extension("synthetic-original");
    std::fs::rename(&path,&saved).unwrap();std::fs::create_dir(&path).unwrap();
    assert!(commit_exact_prevalidated(&service,&mut state,scope,writer,&roster,first).is_err());
    assert!(state.owned_body_heads.is_empty()&&!state.owned_body_format_activated);
    std::fs::remove_dir(&path).unwrap();std::fs::rename(&saved,&path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(),before);
    assert_eq!(commit_exact_prevalidated(&service,&mut state,scope,writer,&roster,first),Ok(Commit::Durable));
    let encoded=std::fs::read(&path).unwrap();
    assert_ne!(encoded,before);
    assert_eq!(commit_exact_prevalidated(&service,&mut state,scope,writer,&roster,first),Ok(Commit::Unchanged));
    assert_eq!(std::fs::read(&path).unwrap(),encoded);
    assert!(commit_exact_prevalidated(&service,&mut state,scope,writer,&roster,BodyHead{digest:[0x66;32],..first}).is_err());
    assert_eq!(std::fs::read(&path).unwrap(),encoded);
    // Nonroot qualification: create+rename allowed, directory open for fsync
    // refused (write+search only). No synthetic fault injection in production.
    assert_ne!(rustix::process::geteuid().as_raw(),0,"run actual nonroot fixture");
    let parent=path.parent().unwrap();
    std::fs::set_permissions(parent,std::fs::Permissions::from_mode(0o300)).unwrap();
    let next=BodyHead{revision:2,digest:[0x88;32],..first};
    let uncertain=commit_exact_prevalidated(&service,&mut state,scope,writer,&roster,next);
    std::fs::set_permissions(parent,std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(uncertain,Ok(Commit::VisibleUncertain));
    assert_eq!(state.owned_body_heads.current(scope,writer,writer,&roster),Ok(Some(next)));
    let actual=std::fs::read(&path).unwrap();assert_ne!(actual,encoded);
    assert_eq!(load_state(dir.path(),Some(&key)).unwrap().owned_body_heads,state.owned_body_heads);
    assert_eq!(commit_exact_prevalidated(&service,&mut state,scope,writer,&roster,next),Ok(Commit::RecoveredDurable));
    assert_eq!(commit_exact_prevalidated(&service,&mut state,scope,writer,&roster,next),Ok(Commit::Unchanged));
    assert_eq!(std::fs::read(&path).unwrap(),actual);
    assert!(service.resource_inventory_durability.confirmed());
}
