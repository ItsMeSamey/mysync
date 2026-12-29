//! Read-only personal app data inventory. No data bytes, private keys, transfer
//! paths, remote account resources or asserted backup/replication completion.
use super::{account_only_resource, scoped_local_owner, resource_entity_id, ServiceState};
use centeral_sdk::protocol::{ResourceKey, ResourceKind};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PersonalAppSummary {
    pub id: String,
    pub display_name: String,
    pub resources: Vec<PersonalAppResource>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PersonalAppResource {
    pub display_name: String,
    pub kind: ResourceKind,
}

// Exact reserved application identities from the existing native folder helper,
// Android BuiltInIntegration/BuildConfig and FileTransferProvider. Never hide
// ordinary apps by name, by a broad prefix, or by the presence of file storage.
pub fn is_transport(id: &str) -> bool {
    matches!(id,
        "centeral.shared-folders" | "dev.itsmesamey.mysync" |
        "com.centeral.desktop.qt" |
        "com.smallthingz.centeralsync" | "com.smallthingz.centeralsync.qa" |
        "com.smallthingz.centeral.files" | "com.smallthingz.centeral.files.qa" |
        "com.smallthingz.centeral.tunnels" | "com.smallthingz.centeral.tunnels.qa" |
        "com.smallthingz.centeral.network" | "com.smallthingz.centeral.network.qa" |
        "com.smallthingz.centeral.desktop" | "com.smallthingz.centeral.desktop.qa" |
        "com.smallthingz.centeralssh" | "com.smallthingz.centeralssh.qa")
}

pub(super) fn project(state: &ServiceState) -> Vec<PersonalAppSummary> {
    if state.local_public_key.is_empty() { return Vec::new(); }
    let app_names: HashMap<_,_> = state.apps.iter()
        .map(|app| (app.id.as_str(), app.display_name.as_str())).collect();
    // Same exact read admission as ensure_resource_locked: legacy unowned
    // resources count as local only when no group holds them. Build one index,
    // not a full groups scan per resource. This is snapshot-only, not hot IPC.
    let shared: HashSet<&ResourceKey> = state.groups.iter().flat_map(|group| &group.resources).collect();
    let pending: HashSet<&ResourceKey> = state.pending_resource_deletions.iter().collect();
    let mut output: BTreeMap<&str,PersonalAppSummary> = BTreeMap::new();
    for resource in &state.resources {
        let app = resource.key.app_id.as_str();
        if is_transport(app) || pending.contains(&resource.key) { continue; }
        let owned = if account_only_resource(resource) { scoped_local_owner(state,resource) }
            else { state.resource_owners.get(&resource_entity_id(&resource.key))
                .map_or_else(|| !shared.contains(&resource.key), |owner| owner == &state.local_public_key) };
        if !owned { continue; }
        // Accounts replicate app resources even when its application is absent
        // locally. Retain the actual ID if no registered display name exists.
        let entry = output.entry(app).or_insert_with(|| PersonalAppSummary {
            id: app.to_owned(),
            display_name: app_names.get(app).filter(|name| !name.trim().is_empty()).copied().unwrap_or(app).to_owned(),
            resources: Vec::new(),
        });
        entry.resources.push(PersonalAppResource {display_name: resource.display_name.clone(),kind:resource.kind});
    }
    let mut rows:Vec<_> = output.into_values().collect();
    for row in &mut rows {row.resources.sort_by(|a,b| a.display_name.cmp(&b.display_name).then_with(|| (a.kind as u8).cmp(&(b.kind as u8))));}
    rows.sort_by(|a,b| a.display_name.cmp(&b.display_name).then_with(|| a.id.cmp(&b.id)));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{AppRecord, ResourceRecord, GroupRecord, ACCOUNT_ONLY_RESOURCE_ID_PREFIX, ACCOUNT_ONLY_RESOURCE_SCOPE_KEY, ACCOUNT_ONLY_RESOURCE_SCOPE_V1};
    fn row(app: &str,id:&str)->ResourceRecord {
        ResourceRecord {key:ResourceKey{app_id:app.into(),resource_id:id.into()},display_name:format!("owned {id}"),
            kind:ResourceKind::KeyValue,public_key:"f".repeat(64),metadata:BTreeMap::new()}
    }
    fn own(state:&mut ServiceState,row:ResourceRecord,owner:&str){
        state.resource_owners.insert(resource_entity_id(&row.key),owner.into());state.resources.push(row);
    }
    #[test]
    fn personal_inventory_exact_owned_including_uninstalled_preserves_nonbuiltins(){
        let local="a".repeat(64);let foreign="b".repeat(64);
        let mut state=ServiceState::default();state.local_public_key=local.clone();
        state.apps.push(AppRecord{id:"app.one".into(),display_name:"Same".into(),protocols:vec![]});
        state.apps.push(AppRecord{id:"app.two".into(),display_name:"Same".into(),protocols:vec![]});
        own(&mut state,row("app.one","normal"),&local);
        own(&mut state,row("app.two","normal"),&local);
        own(&mut state,row("android.only","data"),&local);
        own(&mut state,row("centeral.shared-folders","grant"),&local);
        own(&mut state,row("dev.itsmesamey.mysync","legacy"),&local);
        own(&mut state,row("com.smallthingz.centeral.files","transfer"),&local);
        own(&mut state,row("com.smallthingz.centeral.network","vpn"),&local);
        own(&mut state,row("com.smallthingz.centeralssh","ssh"),&local);
        own(&mut state,row("com.smallthingz.centeral.networking-app","legitimate"),&local);
        own(&mut state,row("foreign.app","foreign"),&foreign);
        state.resources.push(row("legacy.app","own-unshared"));
        let shared=row("legacy.foreign","shared-other");
        state.groups.push(GroupRecord{id:"group".into(),name:"Old group".into(),members:vec![],resources:vec![shared.key.clone()],created_at:0});
        state.resources.push(shared);
        let pending=row("pending.app","deleting");state.pending_resource_deletions.push(pending.key.clone());own(&mut state,pending,&local);
        let mut scoped=row("scoped.app",&format!("{ACCOUNT_ONLY_RESOURCE_ID_PREFIX}state"));
        scoped.metadata.insert(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into());
        own(&mut state,scoped,&local);
        let malformed=row("scoped.invalid",&format!("{ACCOUNT_ONLY_RESOURCE_ID_PREFIX}bad"));own(&mut state,malformed,&local);
        let got=project(&state);let ids:HashSet<_>=got.iter().map(|row|row.id.as_str()).collect();
        for resource in &state.resources {
            let grants=super::super::resource_access::current_access(&state,resource).grants;
            let has_owner=grants.iter().any(|grant| matches!(grant,centeral_sdk::protocol::ResourceAccessGrant::LocalOwner{..}|centeral_sdk::protocol::ResourceAccessGrant::LegacyLocal));
            if !is_transport(&resource.key.app_id)&&!state.pending_resource_deletions.contains(&resource.key){
                assert_eq!(ids.contains(resource.key.app_id.as_str()),has_owner);
            }
        }
        assert_eq!(ids,HashSet::from(["app.one","app.two","android.only","legacy.app","scoped.app","com.smallthingz.centeral.networking-app"]));
        assert_eq!(got.iter().filter(|row|row.display_name=="Same").count(),2);
        assert_eq!(got.iter().find(|row|row.id=="android.only").unwrap().display_name,"android.only");
        assert!(got.iter().all(|row| row.resources.len()==1));
        let json=serde_json::to_string(&got).unwrap();assert!(!json.contains("public_key")&&!json.contains("metadata")&&!json.contains("foreign"));
    }
}

#[cfg(test)]
mod paired {
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use centeral_sdk::{Client, Endpoint, Handler, protocol::{Request, Response,
        ACCOUNT_ONLY_RESOURCE_SCOPE_KEY, ACCOUNT_ONLY_RESOURCE_SCOPE_V1}};
    use std::time::Duration;

    const APP:&str="org.smallthingz.synthetic.android-only";
    const RESOURCE:&str="account-only-v1:owned-app-data";
    const KEY:&str="owned-fixture-settings";
    fn error(error:impl std::fmt::Display)->String{error.to_string()}

    async fn exercise(pair:&mut OwnedMeshPair)->Result<(),String>{
        let endpoint=pair.pair().root().join("ipc-0/endpoint.json");
        // Register and write actual synthetic app data on the first Provider
        // before the second device is even paired, via its existing SDK.
        let original:Vec<u8>=(0..4096).map(|i|(i%251) as u8).collect();
        let initial=original.clone();
        pair.setup_before_pairing(move |_| async move {
            let endpoint:Endpoint=serde_json::from_slice(&std::fs::read(endpoint).map_err(error)?).map_err(error)?;
            let sender=Client::connect_to_endpoint(APP,endpoint).await.map_err(error)?;
            sender.register_app("Owned synthetic Android-only app",vec![]).await.map_err(error)?;
            sender.register_resource(RESOURCE,"Owned settings",ResourceKind::KeyValue,
                BTreeMap::from([(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into())]))
                .await.map_err(error)?;
            sender.kv_put(RESOURCE,KEY,initial).await.map_err(error)?;
            Ok(())
        }).await?;
        let sides=[pair.pair().side(0)?,pair.pair().side(1)?];
        if sides[0].account_id!=sides[1].account_id || sides[0].device_id==sides[1].device_id{return Err("not actual distinct own paired devices".into());}
        let receiver=pair.service(1)?;
        // No app client has connected or registered on the second Provider.
        // Observe actual replicated metadata and read the actual stored bytes
        // through its native request handler as private test evidence first.
        loop {
            let present={let state=receiver.state.lock().await;
                project(&state).iter().any(|app|app.id==APP&&app.resources==vec![PersonalAppResource{display_name:"Owned settings".into(),kind:ResourceKind::KeyValue}])};
            if present&&receiver.handle(APP,Request::KvGet{resource_id:RESOURCE.into(),key:KEY.into()}).await
                ==Response::Value(Some(original.clone())){break;}
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // A later read-only SDK probe (still no RegisterApp on this device)
        // retrieves the existing backup and sees the next live update.
        let probe=pair.pair().client(1,APP).await?;
        if probe.kv_get(RESOURCE,KEY).await.map_err(error)?!=Some(original){return Err("backup differs after opening SDK probe".into());}
        let sender=pair.pair().client(0,APP).await?;
        let updated:Vec<u8>=(0..8192).map(|i|((i*3)%253) as u8).collect();
        sender.kv_put(RESOURCE,KEY,updated.clone()).await.map_err(error)?;
        loop {
            if probe.kv_get(RESOURCE,KEY).await.map_err(error)?==Some(updated.clone()){break;}
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore="explicit owned encrypted pair verifies pre-pairing Android-only app data and subsequent byte-exact replay without a desktop app registration"]
    async fn actual_personal_app_backup_without_receiver_application(){
        let mut pair=OwnedMeshPair::new().expect("owned app backup pair");
        let result=tokio::time::timeout(Duration::from_secs(180),exercise(&mut pair)).await;
        let cleanup=tokio::time::timeout(Duration::from_secs(75),pair.cleanup()).await;
        assert!(matches!(cleanup,Ok(Ok(())))&&pair.owned_remaining().is_empty(),"owned app backup cleanup incomplete");
        assert!(matches!(result,Ok(Ok(()))),"owned app backup pair failed: {result:?}");
    }
}
