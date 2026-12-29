// SPDX-License-Identifier: GPL-3.0-only
//! Retained existing standard reviewed live-folder requester. A pairing
//! record or live connection alone is not a shared root. No legacy fallback.
use centeral_sdk::{Client,live_folder as wire,live_folder_catalog::{FolderCatalogEntry,ReadSelection},
    live_folder_request::{FolderRequester,RequestContext,RequestOperation},
    protocol::{DeviceRecord,Event,EventRecord,OwnAccountFolderContext,SessionOperationId,SessionRecord,SessionStatus,SessionTransport,Target}};
use serde::{Deserialize,Serialize};
use serde_json::{json,Value};
use std::{io::{self,Read,Write},sync::Arc,time::Duration,collections::{BTreeMap,BTreeSet}};
type R<T>=Result<T,&'static str>;
const APP:&str="centeral.shared-folders";
const HEADER_MAX:usize=65536;
const DEADLINE:Duration=Duration::from_secs(15);
#[derive(Deserialize)]
#[serde(tag="kind",rename_all="snake_case",deny_unknown_fields)]
enum Incoming{
    Catalog{version:u16},
    Open{selection:ReadSelection,operation:SessionOperationId},
    Request{request_id:u64,operation:RequestOperation},
    Ack{request_id:u64},
    Close{},
}
#[derive(Clone,Serialize)]
struct BrowseRoot{
    device_id:String,device_name:String,display_name:String,selection:ReadSelection,
    read:bool,
    // These are actual standard upload offer hints only, never implied by
    // READ; independent selected upload session still required. No overwrite,
    // delete, rename, move or trash capability manufactured.
    new_file_upload_hint:bool,
}
fn read_len(input:&mut impl Read,eof:bool)->R<Option<usize>>{
    let mut prefix=[0u8;4];
    match input.read(&mut prefix[..1]).map_err(|_|"browse_input")?{
        0 if eof=>return Ok(None),0=>return Err("browse_truncated"),_=>{}
    }
    input.read_exact(&mut prefix[1..]).map_err(|_|"browse_truncated")?;
    Ok(Some(u32::from_be_bytes(prefix)as usize))
}
fn receive(input:&mut impl Read)->R<Option<Incoming>>{
    let Some(len)=read_len(input,true)? else{return Ok(None);};
    if !(1..=HEADER_MAX).contains(&len){return Err("browse_header_bound");}
    let mut bytes=vec![0;len];input.read_exact(&mut bytes).map_err(|_|"browse_truncated")?;
    if read_len(input,false)?!=Some(0){return Err("browse_unexpected_raw");}
    serde_json::from_slice(&bytes).map(Some).map_err(|_|"browse_header_shape")
}
fn send(output:&mut impl Write,body:Value,raw:&[u8])->R<()>{
    let bytes=serde_json::to_vec(&body).map_err(|_|"browse_output_shape")?;
    if !(1..=HEADER_MAX).contains(&bytes.len())||raw.len()>wire::MAX_READ_BYTES as usize{return Err("browse_output_bound");}
    output.write_all(&(bytes.len()as u32).to_be_bytes()).and_then(|_|output.write_all(&bytes))
        .and_then(|_|output.write_all(&(raw.len()as u32).to_be_bytes())).and_then(|_|output.write_all(raw))
        .and_then(|_|output.flush()).map_err(|_|"browse_output_failed")
}
fn hex64(s:&str)->bool{s.len()==64&&s.bytes().all(|b|b.is_ascii_digit()||matches!(b,b'a'..=b'f'))}
async fn register_if_needed(client:&Client)->R<centeral_sdk::app_unregister::AppRegistrationBinding>{
    // Normal existing Shared folders app identity. Register only if absent
    // or missing READ, matching the Android canonical stable protocol set.
    // Preserve all already registered protocols and display name. No grant,
    // root selection or user permission is created by app registration.
    let before=client.app_registration_binding().await.map_err(|_|"browse_registration")?;
    if before.as_ref().is_none_or(|b|!b.app.protocols.iter().any(|p|p==wire::PROTOCOL)){
        let (name,mut protocols)=before.as_ref().map(|b|(b.app.display_name.clone(),b.app.protocols.clone()))
            .unwrap_or_else(||("Shared folders".into(),vec![centeral_sdk::live_folder_upload::PROTOCOL.into()]));
        protocols.push(wire::PROTOCOL.into());
        // Canonical existing Android Shared folders registration order for
        // new app; leave existing non-read protocol order intact.
        if before.is_none(){protocols.swap(0,1);}
        client.register_app(name,protocols).await.map_err(|_|"browse_registration")?;
    }else{
        let binding=before.ok_or("browse_registration")?;
        binding.validate_for(APP).map_err(|_|"browse_registration")?;
        return Ok(binding);
    }
    let binding=client.app_registration_binding().await.map_err(|_|"browse_registration")?.ok_or("browse_registration")?;
    binding.validate_for(APP).map_err(|_|"browse_registration")?;
    if !binding.app.protocols.iter().any(|p|p==wire::PROTOCOL){return Err("browse_registration");}
    Ok(binding)
}
fn project(account:&str,devices:&[DeviceRecord],online:&BTreeSet<String>,catalog:&[FolderCatalogEntry],
    upload_keys:&[ReadSelection])->R<Vec<(BrowseRoot,FolderCatalogEntry)>>{
    if !hex64(account){return Err("browse_owner");}
    let mut ids=BTreeSet::new();
    if devices.iter().any(|d|!hex64(&d.id)||!ids.insert(d.id.as_str())){return Err("browse_devices");}
    let mut result=Vec::new();
    for row in catalog{
        let selection=ReadSelection::from_entry(row).map_err(|_|"browse_catalog")?;
        let descriptor=&selection.descriptor;
        if descriptor.host_account!=account||selection.resource.app_id!=APP||!online.contains(&descriptor.host_device){continue;}
        let Some(device)=devices.iter().find(|d|d.id==descriptor.host_device&&!d.current&&!d.revoked)else{continue;};
        if result.iter().any(|(root,_):&(BrowseRoot,FolderCatalogEntry)|root.selection==selection){return Err("browse_duplicate_export");}
        let upload=upload_keys.iter().any(|actual|actual==&selection);
        result.push((BrowseRoot{device_id:device.id.clone(),device_name:device.name.clone(),display_name:row.resource.display_name.clone(),
            selection,read:true,new_file_upload_hint:upload},row.clone()));
    }
    Ok(result)
}
async fn get_catalog(client:&Client,account:&str,devices:&[DeviceRecord])->R<(Vec<(BrowseRoot,FolderCatalogEntry)>,BTreeSet<String>)>{
    let metrics=client.connection_metrics().await.map_err(|_|"browse_connection_metadata")?;
    let online:BTreeSet<_>=metrics.into_iter().filter(|m|m.account_public_key==account&&m.generation>0).map(|m|m.device_id).collect();
    let catalog=client.folder_exports().await.map_err(|_|"browse_catalog")?;
    // Standard upload offers remain separately authorized. No capability
    // is inferred from read or from a device label. Unavailable old API
    // cannot cause a browse failure; it cannot advertise upload either.
    let uploads=client.folder_upload_offers().await.unwrap_or_default();
    let upload_keys=uploads.into_iter().filter_map(|offer|{
        // Exact offer structure checked against same reviewed catalog.
        catalog.iter().find(|row|row.descriptor==offer.descriptor&&row.resource.key==offer.resource.key
            &&row.resource.public_key==offer.resource.public_key).and_then(|row|ReadSelection::from_entry(row).ok())
    }).collect::<Vec<_>>();
    Ok((project(account,devices,&online,&catalog,&upload_keys)?,online))
}
async fn wait_open(client:&Client,requested:&SessionRecord,mut cursor:u64)->R<EventRecord>{
    let wait=async{
        loop{
            for event in client.wait_events(cursor,128,Duration::from_millis(250)).await.map_err(|_|"browse_open_unobserved")?{
                cursor=cursor.max(event.sequence);
                if let Event::SessionChanged(row)=&event.event{
                    if row.id!=requested.id{continue;}
                    let mut expected=requested.clone();expected.status=row.status;
                    if &expected!=row{return Err("browse_session_changed");}
                    match row.status{
                        SessionStatus::Open=>return Ok(event),
                        SessionStatus::Rejected|SessionStatus::Closed=>return Err("browse_session_terminal"),
                        _=>{},
                    }
                }
            }
        }
    };
    tokio::time::timeout(DEADLINE,wait).await.map_err(|_|"browse_open_unobserved")?
}
fn result_frame(results:Vec<wire::FolderReadResult>)->R<(Vec<Value>,Vec<u8>)>{
    let mut raw=Vec::new();let mut metadata=Vec::new();
    for result in results{
        match result{
            wire::FolderReadResult::Chunk{offset,bytes,eof}=>{
                let at=raw.len();let len=bytes.len();
                if at.checked_add(len).is_none_or(|n|n>wire::MAX_READ_BYTES as usize){return Err("browse_chunk_bound");}
                raw.extend_from_slice(&bytes);
                metadata.push(json!({"kind":"chunk","offset":offset,"length":len,"raw_offset":at,"eof":eof}));
            }
            other=>metadata.push(serde_json::to_value(other).map_err(|_|"browse_result_shape")?),
        }
    }
    Ok((metadata,raw))
}
async fn work(requester:&mut FolderRequester,input:&mut impl Read,output:&mut impl Write)->R<()>{
    let result=async{
        loop{
            match receive(input)?{
                Some(Incoming::Request{request_id,operation})=>{
                    if requester.next_request_id().map_err(|_|"browse_original_request")?!=request_id{return Err("browse_request_changed");}
                    let (id,parts)=requester.request(operation,DEADLINE).await.map_err(|_|"browse_original_request")?;
                    if id!=request_id{return Err("browse_request_changed");}
                    let (metadata,raw)=result_frame(parts)?;
                    // Consumption ACK is explicit after actual caller staging,
                    // not inferred from writing stdout or receipt availability.
                    send(output,json!({"kind":"reply","request_id":id,"results":metadata}),&raw)?;
                }
                Some(Incoming::Ack{request_id})=>{
                    requester.acknowledge(request_id).map_err(|_|"browse_ack")?;
                    send(output,json!({"kind":"acknowledged","request_id":request_id}),&[])?;
                }
                Some(Incoming::Close{})=>return Ok(true),
                None=>return Ok(false),
                _=>return Err("browse_control_changed"),
            }
        }
    }.await;
    // Exactly one retained cleanup, even after output failure/EOF. Never
    // claim a remote worker join or ACK a result the caller never consumed.
    let closed=requester.acknowledge_and_close().await.is_ok();
    match result{
        Ok(true)=>{send(output,json!({"kind":"closed","local_closed":closed,"remote_settlement":"unobserved"}),&[])?;
            if closed{Ok(())}else{Err("browse_close_uncertain_reported")}},
        Ok(false)=>if closed{Ok(())}else{Err("browse_close_uncertain")},
        Err(error)=>Err(error),
    }
}
async fn serve(input:&mut impl Read,output:&mut impl Write)->R<()>{
    let Some(Incoming::Catalog{version:1})=receive(input)?else{return Err("browse_initial_control");};
    let client=Arc::new(Client::connect(APP).await.map_err(|_|"browse_provider")?.pin_provider_generation().await.map_err(|_|"browse_provider")?);
    let registration=register_if_needed(&client).await?;
    let (account,_)=client.identity().await.map_err(|_|"browse_owner")?;
    if registration.account_public_key!=account{return Err("browse_owner");}
    let devices=client.devices().await.map_err(|_|"browse_devices")?;
    let mut current=devices.iter().filter(|d|d.current&&!d.revoked);
    let local_device=current.next().ok_or("browse_owner")?.id.clone();
    if current.next().is_some()||!hex64(&local_device){return Err("browse_owner");}
    let mut devices=devices;
    let (selection,operation,catalog)=loop{
        let (rows,online)=get_catalog(&client,&account,&devices).await?;
        send(output,json!({"kind":"catalog_begin","version":1,"account":account,"local_device":local_device}),&[])?;
        // Show live reviewed roots as browsable. Active peer with no
        // approved root stays a distinct connection/setup status (not a
        // navigable fake root) so a user can finish sharing.
        let peers=devices.iter().filter(|d|!d.current&&!d.revoked&&online.contains(&d.id)).map(|d|
            json!({"device_id":d.id,"device_name":d.name,"has_reviewed_roots":rows.iter().any(|(r,_)|r.device_id==d.id)})).collect::<Vec<_>>();
        for page in peers.chunks(16){send(output,json!({"kind":"catalog_connections","peers":page}),&[])?;}
        for page in rows.chunks(16){
            send(output,json!({"kind":"catalog_page","roots":page.iter().map(|(root,_)|root).collect::<Vec<_>>()}),&[])?;
        }
        send(output,json!({"kind":"catalog_end"}),&[])?;
        match receive(input)?{
            Some(Incoming::Catalog{version:1})=>{
                let (now,_)=client.identity().await.map_err(|_|"browse_owner")?;
                devices=client.devices().await.map_err(|_|"browse_devices")?;
                if now!=account||devices.iter().filter(|d|d.current&&!d.revoked&&d.id==local_device).count()!=1{return Err("browse_owner");}
            }
            Some(Incoming::Open{selection,operation})=>{
                if !operation.is_valid(){return Err("browse_original_operation");}
                let (_,catalog)=rows.into_iter().find(|(root,_)|root.selection==selection).ok_or("browse_selection_changed")?;
                break (selection,operation,catalog);
            }
            None|Some(Incoming::Close{})=>return Ok(()),
            _=>return Err("browse_control_changed"),
        }
    };
    // Current supported typed READ initial Open, then exact native original
    // guarded route before any data. Caller has durably allocated original
    // operation and never dispatches it again after uncertainty.
    if client.session_operation(operation.clone()).await.map_err(|_|"browse_status")?.is_some(){return Err("browse_original_operation_exists");}
    let cursor=client.poll_events(0,512).await.map_err(|_|"browse_events")?.last().map_or(0,|e|e.sequence);
    let metadata=BTreeMap::from([("centeral.live_folder.export_id".into(),selection.descriptor.export_id.clone()),
        ("centeral.live_folder.export_revision".into(),selection.descriptor.export_revision.to_string())]);
    let requested=client.open_session_idempotent(operation.clone(),Target::device(selection.descriptor.host_device.clone()),
        wire::PROTOCOL,SessionTransport::ReliableStream,metadata).await.map_err(|_|"browse_open_uncertain")?;
    if requested.owner_app!=APP||requested.target!=Target::device(selection.descriptor.host_device.clone())
        ||requested.protocol!=wire::PROTOCOL||requested.status!=SessionStatus::Requested{return Err("browse_open_uncertain");}
    let opened=wait_open(&client,&requested,cursor).await?;
    let Event::SessionChanged(row)=&opened.event else{return Err("browse_open_unobserved");};
    let row=row.clone();
    let original=OwnAccountFolderContext{write:client.session_write_context(&row.id).await.map_err(|_|"browse_original_guard")?,
        registration:registration.clone(),operation};
    let peer=match client.session_peer(&row.id).await{
        Ok(peer)=>peer,
        Err(_)=>{let _=client.close_own_account_folder_if_current(original).await;return Err("browse_original_peer");},
    };
    let context=RequestContext{registration,session:row.clone(),peer,
        export_id:selection.descriptor.export_id.clone(),export_revision:selection.descriptor.export_revision};
    let mut requester=match FolderRequester::adopt_own_account_from_original(client.clone(),context,opened,catalog,original.clone()).await{
        Ok(requester)=>requester,
        Err(_)=>{let _=client.close_own_account_folder_if_current(original).await;return Err("browse_original_adoption");},
    };
    if let Err(error)=send(output,json!({"kind":"opened","selection":selection,"operation":original.operation,"session":row.id,"guard":original}),&[]){
        let _=requester.acknowledge_and_close().await;return Err(error);
    }
    work(&mut requester,input,output).await
}
pub(super) async fn run()->R<()>{
    let mut input=io::stdin().lock();let mut output=io::stdout().lock();
    match serve(&mut input,&mut output).await{
        Ok(())=>Ok(()),Err("browse_close_uncertain_reported")=>Err("browse_close_uncertain"),
        Err(error)=>{let _=send(&mut output,json!({"kind":"error","code":error}),&[]);Err(error)}
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use centeral_sdk::{live_folder_catalog::{ExportDescriptor,ExportState},protocol::{ResourceKey,ResourceKind,ResourceRecord}};
    fn device(id:char,name:&str,current:bool,revoked:bool)->DeviceRecord{
        DeviceRecord{id:id.to_string().repeat(64),name:name.into(),platform:"android".into(),
            added_at:1,last_seen_at:1,current,revoked}
    }
    fn row(device:char,export:&str)->FolderCatalogEntry{
        FolderCatalogEntry{resource:ResourceRecord{key:ResourceKey{app_id:APP.into(),resource_id:export.into()},
            display_name:"Owned synthetic root".into(),kind:ResourceKind::BlobStore,public_key:"f".repeat(64),metadata:BTreeMap::new()},
            descriptor:ExportDescriptor{version:1,export_id:export.into(),export_revision:1,protocol:wire::PROTOCOL.into(),
                host_account:"a".repeat(64),host_device:device.to_string().repeat(64),resource_public_key:"f".repeat(64),
                root:wire::ROOT_HANDLE.into(),state:ExportState::Active}}
    }
    #[test]fn exact_distinct_peer_not_display_name_and_only_live_reviewed_root(){
        let devices=vec![device('c',"Same",false,false),device('b',"Same",false,false),
            device('d',"Another",false,false),device('e',"Revoked",false,true),device('a',"Local",true,false)];
        let reviewed=vec![row('b',"owned-b"),row('c',"owned-c"),row('e',"owned-e"),row('a',"owned-local")];
        let online=BTreeSet::from(["b".repeat(64),"d".repeat(64),"e".repeat(64),"a".repeat(64)]);
        let selected=ReadSelection::from_entry(&reviewed[0]).unwrap();
        let roots=project(&"a".repeat(64),&devices,&online,&reviewed,&[selected.clone()]).unwrap();
        assert_eq!(roots.len(),1);assert_eq!(roots[0].0.device_id,"b".repeat(64));
        assert_eq!(roots[0].0.selection,selected);assert!(roots[0].0.new_file_upload_hint);
        let mut both=online.clone();both.insert("c".repeat(64));
        let roots=project(&"a".repeat(64),&devices,&both,&reviewed,&[]).unwrap();
        assert_eq!(roots.len(),2);assert_ne!(roots[0].0.device_id,roots[1].0.device_id);
        assert!(roots.iter().all(|(r,_)|!r.new_file_upload_hint));
        let mut duplicate=reviewed.clone();duplicate.push(reviewed[0].clone());
        assert!(project(&"a".repeat(64),&devices,&both,&duplicate,&[]).is_err());
    }
    #[test]fn copy_chunks_raw_not_json_and_exact_ack_control(){
        let (metadata,raw)=result_frame(vec![wire::FolderReadResult::Chunk{offset:7,bytes:vec![0,255,1],eof:true}]).unwrap();
        assert_eq!(raw,vec![0,255,1]);assert_eq!(metadata[0],json!({"kind":"chunk","offset":7,"length":3,"raw_offset":0,"eof":true}));
        let body=br#"{"kind":"ack","request_id":4}"#;
        let mut frame=Vec::new();frame.extend_from_slice(&(body.len()as u32).to_be_bytes());frame.extend_from_slice(body);frame.extend_from_slice(&0u32.to_be_bytes());
        assert!(matches!(receive(&mut frame.as_slice()).unwrap(),Some(Incoming::Ack{request_id:4})));
    }
}
