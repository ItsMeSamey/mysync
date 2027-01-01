//! Exact metadata-only owned operation scope registration/retirement.
//! No generic app permission, backend, persistent wake, payload or path
//! supplied by caller. Actual reviewed OS app actor must construct and retain
//! its original admission guard and current generation proof. Neither this
//! internal token nor structural decode grants an external principal.
use super::*;
use centeral_sdk::{owned_body::{BodyScope,Id},protocol::{OWNED_OPERATION_RESOURCE_ID_PREFIX,OWNED_OPERATION_RESOURCE_SCOPE_V1}};

pub(super) struct Admission<G>{
    app:String,resource:ResourceKey,display:String,account:Id,local:Id,owner_generation:Id,
    _original: G,
}
impl<G> Admission<G>{
    // Trusted broker only: all fields originate in actual verified OS app
    // identity, authenticated current account/local device and reviewed fixed
    // app resource selection. The guard must prohibit owner retirement during
    // final state commit; direct caller DTO construction is not supported.
    pub(super) fn reviewed(app:String,slug:&str,display:String,account:Id,local:Id,owner_generation:Id,guard:G)->Result<Self,&'static str>{
        let id=format!("{OWNED_OPERATION_RESOURCE_ID_PREFIX}{slug}");
        if !validate_app_id(&app)||!validate_resource_id(&id)||slug.is_empty()
            ||display.trim().is_empty()||display.trim().len()>MAX_DISPLAY_NAME_BYTES
            ||account==[0;32]||local==[0;32]||owner_generation==[0;32]{return Err("owned-operation-owner");}
        Ok(Self{resource:ResourceKey{app_id:app.clone(),resource_id:id},app,display:display.trim().into(),account,local,owner_generation,_original:guard})
    }
    pub(super) fn generation(&self)->Id{self.owner_generation}
    fn matches(&self,state:&ServiceState)->bool{
        state.local_public_key==hex::encode(self.account)
            &&state.devices.iter().filter(|d|d.current&&!d.revoked).count()==1
            &&state.devices.iter().any(|d|d.current&&!d.revoked&&d.id==hex::encode(self.local))
    }
}

pub(super) const PREDECESSOR_KEY:&str="centeral.owned_operation_predecessor_v1";
pub(super) fn incarnation(account:Id,key:&ResourceKey,predecessor:Id)->Id {
    use sha2::Digest;
    let mut h=sha2::Sha256::new();
    h.update(b"MySync owned operation scope incarnation v1\0");
    h.update(account);
    for field in [&key.app_id,&key.resource_id]{
        let bytes=field.as_bytes();h.update((bytes.len() as u32).to_be_bytes());h.update(bytes);
    }
    h.update(predecessor);h.finalize().into()
}
pub(super) fn predecessor(metadata:&BTreeMap<String,String>)->Option<Id>{
    let raw=metadata.get(PREDECESSOR_KEY)?;let id=decode_public_key(raw).ok()?;
    (hex::encode(id)==*raw).then_some(id)
}
// Keep the exact causal predecessor as well as the retired incarnation in
// one compact fixed-width durable marker. No lifetime history per scope.
pub(super) fn retired_marker(scope:BodyScope,previous:Id)->String{
    let mut bytes=[0u8;64];bytes[..32].copy_from_slice(&scope.resource_incarnation);bytes[32..].copy_from_slice(&previous);hex::encode(bytes)
}
pub(super) fn retired_scope(account:Id,key:&ResourceKey,raw:&str)->Option<(BodyScope,Id)>{
    if raw.len()!=128||!raw.is_ascii(){return None;}
    let id=decode_public_key(&raw[..64]).ok()?;let previous=decode_public_key(&raw[64..]).ok()?;
    let scope=BodyScope{account,resource_incarnation:id};
    (scope.valid()&&id==incarnation(account,key,previous)&&retired_marker(scope,previous)==raw).then_some((scope,previous))
}
pub(super) fn record_scope(account:Id,record:&ResourceRecord)->Option<BodyScope>{
    let previous=predecessor(&record.metadata)?;
    let scope=BodyScope{account,resource_incarnation:decode_public_key(&record.public_key).ok()?};
    (scope.valid()&&scope.resource_incarnation==incarnation(account,&record.key,previous)).then_some(scope)
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum ScopeCommit {Durable(BodyScope),Unchanged(BodyScope),RecoveredDurable(BodyScope),VisibleUncertain}
fn current_scope(state:&ServiceState,key:&ResourceKey)->Option<BodyScope>{
    let record=state.resources.iter().find(|r|&r.key==key)?;
    if record.kind!=ResourceKind::OwnedOperationFeed||!valid_resource_record_shape(record)
        ||!scoped_local_owner(state,record)||state.pending_resource_deletions.contains(key){return None;}
    let scope=record_scope(decode_public_key(&state.local_public_key).ok()?,record)?;
    (scope.valid()&&state.owned_body_format_activated).then_some(scope)
}
fn directory_confirmed(service:&CenteralService)->bool{
    if service.resource_inventory_durability.confirmed(){return true;}
    if sync_service_state_directory(&service.base_path).is_ok(){service.resource_inventory_durability.directory_only();}
    service.resource_inventory_durability.confirmed()
}
impl CenteralService{
    /// Actual dedicated scope registration never calls BackendWorker::create,
    /// generic register_resource, or durable Event::ResourceChanged.
    /// Delivery after durable account revision is an external exact negotiated
    /// own-device account-frame/notification action, not assumed by this result.
    pub(super) async fn register_owned_operation_scope<G>(&self,admission:&Admission<G>,
        mut live:impl FnMut(&ServiceState)->bool)->Result<ScopeCommit,String>{
        let key=&admission.resource;let storage=storage_id(key);
        let _lifecycle=self.resource_lifecycle_lock(&storage).lock_owned().await;
        let mut state=self.state.lock().await;
        if !admission.matches(&state)||!live(&state){return Err("owned-operation-owner".into());}
        if let Some(scope)=current_scope(&state,key){
            let confirmed=self.resource_inventory_durability.confirmed();
            if !directory_confirmed(self){return Ok(ScopeCommit::VisibleUncertain);}
            if !admission.matches(&state)||!live(&state){return Err("owned-operation-owner".into());}
            return Ok(if confirmed{ScopeCommit::Unchanged(scope)}else{ScopeCommit::RecoveredDurable(scope)});
        }
        let entity=resource_entity_id(key);
        let retired=state.owned_operation_tombstones.get(&entity).cloned();
        if state.resources.iter().any(|r|&r.key==key)||state.resource_owners.contains_key(&entity)
            ||state.pending_resource_deletions.contains(key)
            ||(state.account_entity_revisions.resource_tombstones.contains_key(&entity)&&retired.is_none()){
            return Err("owned-operation-scope-conflict".into());
        }
        // A previous visible but uncertain retirement must be confirmed
        // before a new incarnation can replace this stable scope marker.
        if !directory_confirmed(self){return Ok(ScopeCommit::VisibleUncertain);}
        // No adoption or deletion of an unresolved previous backend.
        if !matches!(std::fs::symlink_metadata(self.resource_path(key)),Err(e) if e.kind()==std::io::ErrorKind::NotFound){
            return Err("owned-operation-backend-conflict".into());
        }
        let first_app=!state.apps.iter().any(|a|a.id==admission.app);
        if state.resources.len()>=MAX_ACCOUNT_RESOURCES||(first_app&&state.apps.len()>=MAX_ACCOUNT_APPS){
            return Err("owned-operation-registration-limit".into());
        }
        let previous=match retired.as_deref(){None=>[0;32],Some(raw)=>retired_scope(admission.account,key,raw).ok_or("owned-operation-tombstone")?.0.resource_incarnation};
        let scope=BodyScope{account:admission.account,resource_incarnation:incarnation(admission.account,key,previous)};
        if !scope.valid(){return Err("owned-operation-incarnation".into());}
        let record=ResourceRecord{key:key.clone(),display_name:admission.display.clone(),
            kind:ResourceKind::OwnedOperationFeed,public_key:hex::encode(scope.resource_incarnation),
            metadata:BTreeMap::from([(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),OWNED_OPERATION_RESOURCE_SCOPE_V1.into()),(PREDECESSOR_KEY.into(),hex::encode(previous))])};
        if !valid_resource_record_shape(&record)||!admission.matches(&state)||!live(&state){
            return Err("owned-operation-owner".into());
        }
        let old_apps=state.apps.len();let old_resources=state.resources.len();let activation=state.owned_body_format_activated;
        let mask=AccountStateSyncChangeMask{apps:first_app,resources:true,resource_owners:true,..Default::default()};
        let mut rollback=AccountRevisionRollback::snapshot(&state,mask);
        if first_app{state.apps.push(AppRecord{id:admission.app.clone(),display_name:admission.display.clone(),protocols:Vec::new()});}
        state.resources.push(record);state.resource_owners.insert(entity.clone(),hex::encode(admission.account));
        state.owned_body_format_activated=true;state.owned_operation_tombstones.remove(&entity);
        let result=prepare_account_state_revision_scoped(&mut state,&mut rollback,mask)
            .and_then(|_|self.persist_resource_registry(&state));
        match result{
            Ok(ResourceRegistryCommit::Durable)=>Ok(ScopeCommit::Durable(scope)),
            Ok(ResourceRegistryCommit::VisibleUncertain(_))=>Ok(ScopeCommit::VisibleUncertain),
            Err(error)=>{
                state.apps.truncate(old_apps);state.resources.truncate(old_resources);
                state.resource_owners.remove(&entity);state.owned_body_format_activated=activation;
                if let Some(old)=retired{state.owned_operation_tombstones.insert(entity,old);}
                rollback.restore(&mut state);Err(error)
            }
        }
    }
    /// Exact explicit scope retirement after original typed actor closes new
    /// opens, proves every old pending/captured worker terminal, and owner
    /// authorizes metadata retirement. No application body deletion.
    pub(super) async fn retire_owned_operation_scope<G>(&self,admission:&Admission<G>,scope:BodyScope,
        mut live:impl FnMut(&ServiceState)->bool,mut old_sources_terminal:impl FnMut(BodyScope)->bool)
        ->Result<ScopeCommit,String>{
        let key=&admission.resource;let storage=storage_id(key);
        let _lifecycle=self.resource_lifecycle_lock(&storage).lock_owned().await;
        let mut state=self.state.lock().await;
        if !admission.matches(&state)||!live(&state)||scope.account!=admission.account||!old_sources_terminal(scope){
            return Err("owned-operation-retirement".into());
        }
        let entity=resource_entity_id(key);
        if current_scope(&state,key)!=Some(scope){
            // Exact old retirement replay only: marker binds the original
            // incarnation, never grant or remove a newer current scope.
            if state.resources.iter().any(|r|&r.key==key)||
                state.owned_operation_tombstones.get(&entity).and_then(|raw|retired_scope(admission.account,key,raw)).map(|(retired,_)|retired)!=Some(scope){
                return Err("owned-operation-retirement".into());
            }
            let confirmed=self.resource_inventory_durability.confirmed();
            if !directory_confirmed(self){return Ok(ScopeCommit::VisibleUncertain);}
            if !admission.matches(&state)||!live(&state){return Err("owned-operation-owner".into());}
            return Ok(if confirmed{ScopeCommit::Unchanged(scope)}else{ScopeCommit::RecoveredDurable(scope)});
        }
        let index=state.resources.iter().position(|r|&r.key==key).ok_or("owned-operation-retirement")?;
        if state.owned_operation_tombstones.contains_key(&entity)||state.pending_resource_deletions.contains(key)
            ||!matches!(std::fs::symlink_metadata(self.resource_path(key)),Err(e) if e.kind()==std::io::ErrorKind::NotFound){
            return Err("owned-operation-retirement-conflict".into());
        }
        let mask=AccountStateSyncChangeMask{resources:true,resource_owners:true,..Default::default()};
        let mut rollback=AccountRevisionRollback::snapshot(&state,mask);
        let owner=state.resource_owners.get(&entity).cloned().ok_or("owned-operation-owner")?;
        let previous=predecessor(&state.resources[index].metadata).ok_or("owned-operation-predecessor")?;
        let record=state.resources.remove(index);
        state.resource_owners.remove(&entity);
        let removed=state.owned_body_heads.retire_scope(scope);
        state.owned_operation_tombstones.insert(entity.clone(),retired_marker(scope,previous));
        let result=prepare_account_state_revision_scoped(&mut state,&mut rollback,mask)
            .and_then(|_|if state.account_entity_revisions.resource_tombstones.contains_key(&entity){
                self.persist_resource_registry(&state)
            }else{Err("owned-operation-tombstone".into())});
        match result{
            Ok(ResourceRegistryCommit::Durable)=>Ok(ScopeCommit::Durable(scope)),
            Ok(ResourceRegistryCommit::VisibleUncertain(_))=>Ok(ScopeCommit::VisibleUncertain),
            Err(error)=>{
                state.resources.insert(index,record);state.resource_owners.insert(entity.clone(),owner);
                state.owned_operation_tombstones.remove(&entity);
                rollback.restore(&mut state);
                state.owned_body_heads.restore_retired(&removed).map_err(|_|"owned-operation-retirement-rollback")?;Err(error)
            }
        }
    }
}

#[cfg(test)]mod tests{
    use super::*;
    #[test]fn deterministic_scope_incarnation_binds_exact_account_app_resource_and_previous(){
        let key=ResourceKey{app_id:"synthetic.owner".into(),resource_id:"account-only-v1:mysync-owned-operations-v1:operations".into()};
        let first=incarnation([1;32],&key,[0;32]);
        assert_eq!(first,incarnation([1;32],&key,[0;32]));
        assert_ne!(first,incarnation([2;32],&key,[0;32]));
        assert_ne!(first,incarnation([1;32],&key,[3;32]));
        let different=ResourceKey{app_id:"synthetic.else".into(),..key.clone()};
        assert_ne!(first,incarnation([1;32],&different,[0;32]));
        let different=ResourceKey{resource_id:"account-only-v1:mysync-owned-operations-v1:other".into(),..key};
        assert_ne!(first,incarnation([1;32],&different,[0;32]));
    }
    #[tokio::test]async fn actual_metadata_scope_register_restart_conflict_and_retire_never_creates_backend(){
        let dir=tempfile::tempdir().unwrap();let state_key=[0x37;32];let account=[0x28;32];let local=[0x39;32];
        let service=CenteralService::open_with_state_key(dir.path().to_path_buf(),Some(state_key)).unwrap();
        service.set_local_public_key(hex::encode(account)).await.unwrap();
        {
            let mut state=service.state.lock().await;state.devices.clear();
            state.devices.push(DeviceRecord{id:hex::encode(local),name:"Synthetic".into(),platform:"test".into(),added_at:1,last_seen_at:1,current:true,revoked:false});
            service.persist(&state).unwrap();
        }
        let a=Admission::reviewed("synthetic.owner".into(),"operations","Fixture".into(),account,local,[4;32],()).unwrap();
        let path=service.resource_path(&a.resource);
        assert!(service.register_owned_operation_scope(&a,|_|false).await.is_err());assert!(!path.exists());
        let ScopeCommit::Durable(scope)=service.register_owned_operation_scope(&a,|_|true).await.unwrap()else{panic!()};
        assert_eq!(hex::encode(scope.resource_incarnation),"af9182beb27dc2c0308dc3eff1d637456bce9752722cac9f082fb71c1e5fa649");assert!(!path.exists());let bytes=std::fs::read(state_path(dir.path())).unwrap();
        assert_eq!(service.register_owned_operation_scope(&a,|_|true).await.unwrap(),ScopeCommit::Unchanged(scope));
        assert_eq!(std::fs::read(state_path(dir.path())).unwrap(),bytes);
        let reopened=load_state(dir.path(),Some(&state_key)).unwrap();assert_eq!(current_scope(&reopened,&a.resource),Some(scope));
        assert!(service.retire_owned_operation_scope(&a,scope,|_|true,|_|false).await.is_err());
        assert_eq!(std::fs::read(state_path(dir.path())).unwrap(),bytes);
        assert_eq!(service.retire_owned_operation_scope(&a,scope,|_|true,|_|true).await.unwrap(),ScopeCommit::Durable(scope));
        assert!(!path.exists());let retired=load_state(dir.path(),Some(&state_key)).unwrap();
        assert!(retired.owned_body_format_activated&&retired.owned_operation_tombstones.get(&resource_entity_id(&a.resource)).and_then(|raw|retired_scope(account,&a.resource,raw))==Some((scope,[0;32])));
        assert_eq!(current_scope(&retired,&a.resource),None);
        assert_eq!(service.retire_owned_operation_scope(&a,scope,|_|true,|_|true).await.unwrap(),ScopeCommit::Unchanged(scope));
        let ScopeCommit::Durable(next)=service.register_owned_operation_scope(&a,|_|true).await.unwrap()else{panic!()};
        assert_ne!(scope,next);assert_eq!(next.resource_incarnation,incarnation(account,&a.resource,scope.resource_incarnation));assert!(!path.exists());
        assert!(service.retire_owned_operation_scope(&a,scope,|_|true,|_|true).await.is_err());
        assert_eq!(service.retire_owned_operation_scope(&a,next,|_|true,|_|true).await.unwrap(),ScopeCommit::Durable(next));
        let retired_next=load_state(dir.path(),Some(&state_key)).unwrap();
        let raw=retired_next.owned_operation_tombstones.get(&resource_entity_id(&a.resource)).unwrap();
        assert_eq!(retired_scope(account,&a.resource,raw),Some((next,scope.resource_incarnation)));
        assert_eq!(retired_scope(account,&a.resource,&retired_marker(next,[3;32])),None);
        assert_eq!(retired_scope([7;32],&a.resource,raw),None);
    }
}
