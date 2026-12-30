// SPDX-License-Identifier: MIT
#![forbid(unsafe_code)]
//! Private stdio adapter for the native Qt view. This process never owns or
//! starts the Provider; its EOF cannot retire any independent service.
use centeral_sdk::{Client,protocol::{ConnectionMetricRecord,ConnectionRoute,DeviceRecord,ResourceInventoryStatus}};
use serde::Deserialize;
use serde_json::{Value,json};
use std::{collections::{HashMap,HashSet},io::{self,BufRead,Write},time::Duration};
use tokio::sync::mpsc;
// Dedicated read-only adapter identity. Never inherit the old GUI app's
// stored registration, resources or historical events.
const APP_ID:&str="com.centeral.desktop.qt";
const CAP:usize=1024*1024;
const MAX_COMMANDS:usize=16;
const QUERY_TIMEOUT:Duration=Duration::from_secs(8);
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    v:u8,id:String,op:String,generation:String,
    #[serde(default)] payload:Option<String>,
    #[serde(default)] request_id:Option<String>,
    #[serde(default)] accept:Option<bool>,
    #[serde(default)] expires_ms:Option<String>,
    #[serde(default)] review_revision:Option<String>,
}
fn valid_revision(value:&str)->bool {
    value.len()==32&&value.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))
}
fn valid_id(value:&str,bound:usize)->bool {
    !value.is_empty()&&value.len()<=bound&&value.bytes().all(|x|x.is_ascii_digit())
}
impl Command {
    fn valid(&self)->bool {
        if self.v!=1||!valid_id(&self.id,20)||self.id.parse::<u64>().ok().is_none_or(|id|id==0||id.to_string()!=self.id)||self.generation.len()>256{return false}
        match self.op.as_str(){
            "snapshot"|"create_invite"|"create_account"|"request_mail_sync"=>
                self.payload.is_none()&&self.request_id.is_none()&&self.accept.is_none()&&self.expires_ms.is_none()&&self.review_revision.is_none(),
            "join_invite"=>self.payload.as_ref().is_some_and(|p|!p.is_empty()&&p.len()<=8192)
                &&self.request_id.is_none()&&self.accept.is_none()&&self.expires_ms.is_none()&&self.review_revision.is_none(),
            "respond_pairing"=>self.payload.is_none()&&self.request_id.as_ref().is_some_and(|p|!p.is_empty()&&p.len()<=256)
                &&self.accept.is_some()&&self.expires_ms.as_ref().is_some_and(|p|valid_id(p,20)&&p.parse::<u64>().is_ok())
                &&self.review_revision.as_ref().is_some_and(|p|valid_revision(p)),
            _=>false
        }
    }
}
// Never use unbounded read_until/read_line against the child input.
fn line(reader:&mut impl BufRead)->io::Result<Option<Vec<u8>>>{
    let mut bytes=Vec::new();
    loop{
        let input=reader.fill_buf()?;
        if input.is_empty(){
            return if bytes.is_empty(){Ok(None)}else{Err(io::ErrorKind::UnexpectedEof.into())}
        }
        let newline=input.iter().position(|&b|b==b'\n');
        let count=newline.map_or(input.len(),|n|n+1);
        let content=if newline.is_some(){count-1}else{count};
        if bytes.len().checked_add(content).is_none_or(|n|n>CAP){return Err(io::ErrorKind::InvalidData.into())}
        bytes.extend_from_slice(&input[..content]);reader.consume(count);
        if newline.is_some(){return Ok(Some(bytes))}
    }
}
fn read_commands(mut reader:impl BufRead,tx:mpsc::Sender<Command>){
    while let Ok(Some(bytes))=line(&mut reader){
        let Ok(command)=serde_json::from_slice::<Command>(&bytes)else{return};
        if !command.valid()||tx.blocking_send(command).is_err(){return}
    }
}
fn send(out:&mut impl Write,body:Value)->io::Result<()>{
    // All caller-produced fields have independent size bounds; reject any
    // unexpected serialization expansion before printing.
    let bytes=serde_json::to_vec(&body).map_err(|_|io::ErrorKind::InvalidData)?;
    if bytes.len()>CAP{return Err(io::ErrorKind::InvalidData.into())}
    out.write_all(&bytes)?;out.write_all(b"\n")?;out.flush()
}
#[derive(Clone,PartialEq,Eq)]
struct Owner{account:String,device:String}
struct Bound{owner:Owner,client:Client,revision:u64,owner_revision:u64}
impl Bound{
    fn same(&self,other:&Self)->bool{
        self.owner==other.owner&&self.owner_revision==other.owner_revision&&self.client.shares_pinned_provider_generation(&other.client)
    }
}
enum Probe{Offline,Ready(Bound,Vec<DeviceRecord>,Vec<ConnectionMetricRecord>)}
fn public_id(value:&str)->bool{
    value.len()==64&&value.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))
}
// Only the actual authenticated Provider describes its owner. This adapter
// never loads local account/device seeds, registry files, or a credential
// store; absence of a Provider is merely offline, not proof of no account.
fn provider_owner(account:&str,devices:&[DeviceRecord])->Option<Owner>{
    if !public_id(account)||devices.len()>2048{return None}
    let mut current=devices.iter().filter(|d|d.current);
    let device=current.next()?;
    if device.revoked||!public_id(&device.id)||current.next().is_some(){return None}
    if devices.iter().filter(|d|d.id==device.id).count()!=1{return None}
    Some(Owner{account:account.to_owned(),device:device.id.clone()})
}
async fn probe()->Probe{
    let result=async{
        let client=Client::connect(APP_ID).await.map_err(|_|())?;
        let pinned=client.pin_provider_generation().await.map_err(|_|())?;
        // Capture exact volatile Provider revision before status reads. A
        // roster/owner transition (including A→B→A) during those reads
        // invalidates the attempt; never advance the observation cursor to
        // a revision newer than the visible coherent snapshot.
        for _ in 0..3 {
            let before=pinned.desktop_status_revision(None,Duration::ZERO).await.map_err(|_|())?;
            let (account,_)=pinned.identity().await.map_err(|_|())?;
            let devices=pinned.devices().await.map_err(|_|())?;
            let first=provider_owner(&account,&devices).ok_or(())?;
            let metrics=pinned.connection_metrics().await.unwrap_or_default();
            let (account,_)=pinned.identity().await.map_err(|_|())?;
            let devices=pinned.devices().await.map_err(|_|())?;
            let current=provider_owner(&account,&devices).ok_or(())?;
            let after=pinned.desktop_status_revision(None,Duration::ZERO).await.map_err(|_|())?;
            let again=client.pin_provider_generation().await.map_err(|_|())?;
            if !pinned.shares_pinned_provider_generation(&again){return Err(())}
            // Provider owner epoch advances on every committed account or
            // current-device transition, even an A -> B -> A entirely between
            // probes. Device names/routes alone keep the view owner.
            if first==current&&before==after&&after.0>0&&after.0<u64::MAX&&after.1>0&&after.1<=after.0{
                return Ok(Probe::Ready(Bound{owner:current,client:pinned,revision:after.0,owner_revision:after.1},devices,metrics))
            }
        }
        Err(())
    };
    match tokio::time::timeout(QUERY_TIMEOUT,result).await{Ok(Ok(p))=>p,_=>Probe::Offline}
}
fn bounded_text(s:&str,limit:usize)->bool{!s.is_empty()&&s.len()<=limit&&!s.contains('\0')}
fn route_and_inventory(owner:&Owner,device:&DeviceRecord,metrics:&[ConnectionMetricRecord])->(&'static str,&'static str){
    let matching=metrics.iter().filter(|m|m.account_public_key==owner.account&&m.device_id==device.id);
    let Some(metric)=matching.clone().max_by_key(|m|m.generation)else{return ("linked","unknown")};
    if matching.filter(|m|m.generation==metric.generation).count()!=1{return ("unknown","unknown")}
    let route=match metric.route{
        ConnectionRoute::Direct if metric.selected_local_candidate.is_some()=>"direct_local",
        ConnectionRoute::Direct=>"direct",ConnectionRoute::Relayed=>"relay",ConnectionRoute::Unknown=>"unknown"
    };
    let status=if device.current||device.revoked||metric.generation==0{None}else{metric.resource_inventory_status};
    let inventory=match status{
        None=>"unknown",Some(ResourceInventoryStatus::WaitingHello)=>"waiting_hello",
        Some(ResourceInventoryStatus::Incompatible)=>"incompatible",Some(ResourceInventoryStatus::Reconciling)=>"reconciling",
        Some(ResourceInventoryStatus::Current)=>"current",Some(ResourceInventoryStatus::RetryWaiting)=>"retry_waiting",
        Some(ResourceInventoryStatus::Deferred)=>"deferred"
    };
    (route,inventory)
}
fn presentation(owner:&Owner,devices:&[DeviceRecord],metrics:&[ConnectionMetricRecord])->Option<Vec<Value>>{
    if devices.len()>2048||provider_owner(&owner.account,devices).as_ref()!=Some(owner){return None}
    let mut seen=HashSet::new();let mut rows=Vec::new();
    for d in devices{
        if !bounded_text(&d.id,256)||!bounded_text(&d.name,512)||!bounded_text(&d.platform,128)||!seen.insert(&d.id){return None}
        let (route,sync)=route_and_inventory(owner,d,metrics);
        rows.push(json!({"id":d.id,"name":d.name,"platform":d.platform,"current":d.current,"revoked":d.revoked,"route":route,"sync":sync}));
    }
    Some(rows)
}
struct State{epoch:u64,revision:u64,content:Value,status:&'static str,bound:Option<Bound>,snapshot:Value}
impl State{
    fn new()->Self{Self{epoch:0,revision:0,content:Value::Null,status:"offline",bound:None,snapshot:Value::Null}}
    fn generation(&self)->String{format!("view-{}",self.epoch)}
    fn apply(&mut self,result:Probe)->io::Result<bool>{
        let (status,bound,devices)=match result{
            Probe::Offline=>("offline",None,vec![]),
            Probe::Ready(bound,d,m)=>match presentation(&bound.owner,&d,&m){
                Some(rows)=>("ready",Some(bound),rows),
                None=>("offline",None,vec![])
            }
        };
        let same=self.status==status&&match (&self.bound,&bound){(Some(a),Some(b))=>a.same(b),(None,None)=>true,_=>false};
        if self.epoch==0||!same{self.epoch=self.epoch.checked_add(1).ok_or(io::ErrorKind::InvalidData)?}
        self.status=status;self.bound=bound;
        // This product host is genuinely read-only. Pairing, setup and
        // BetterMail capabilities remain unavailable; no mutation SDK calls
        // are compiled into this adapter and no pairing review is requested.
        let next=json!({"generation":self.generation(),"status":status,"devices":devices,"pairing":[],"mail":"unavailable",
            "can_pair":false,"can_create_account":false,"can_join":false,"can_sync":false});
        let different=next!=self.content;
        if different {
            self.revision=self.revision.checked_add(1).ok_or(io::ErrorKind::InvalidData)?;
            self.content=next;
            self.snapshot=self.content.clone();
            self.snapshot.as_object_mut().ok_or(io::ErrorKind::InvalidData)?
                .insert("snapshot_revision".into(),Value::String(self.revision.to_string()));
        }
        Ok(different)
    }
    fn reply(&self,command:&Command)->Value{
        if command.op=="snapshot"{json!({"v":1,"id":command.id,"ok":true,"snapshot":self.snapshot})}
        else{json!({"v":1,"id":command.id,"ok":false,"error":if command.generation!=self.generation(){"owner_changed"}else{"unavailable"}})}
    }
}
#[cfg(target_os="linux")]
mod watch{
    use super::*;
    use rustix::{fs::inotify,io::Errno};
    use std::{mem::MaybeUninit,os::{fd::OwnedFd,unix::ffi::OsStrExt}};
    use tokio::io::unix::AsyncFd;
    pub struct Watch{fd:AsyncFd<OwnedFd>,names:HashMap<i32,HashMap<Vec<u8>,bool>>}
    impl Watch{
        pub fn new()->Option<Self>{
            let fd=inotify::init(inotify::CreateFlags::CLOEXEC|inotify::CreateFlags::NONBLOCK).ok()?;
            let mut names:HashMap<i32,HashMap<Vec<u8>,bool>>=HashMap::new();
            let endpoint=centeral_sdk::default_endpoint_path();
            let parent=endpoint.parent()?;
            let mut paths=vec![(parent.to_path_buf(),endpoint.file_name()?.as_bytes().to_vec(),false)];
            // If Provider has never created its endpoint directory, watch
            // the nearest expected ancestor for that exact directory name.
            // No recursive traversal or watches of private credential paths.
            if let (Some(ancestor),Some(leaf))=(parent.parent(),parent.file_name()){
                paths.push((ancestor.to_path_buf(),leaf.as_bytes().to_vec(),true));
            }
            for (path,name,topology) in paths {
                let Ok(wd)=inotify::add_watch(&fd,&path,inotify::WatchFlags::ONLYDIR|inotify::WatchFlags::DONT_FOLLOW|
                    inotify::WatchFlags::CREATE|inotify::WatchFlags::CLOSE_WRITE|inotify::WatchFlags::MOVED_TO|inotify::WatchFlags::MOVED_FROM|
                    inotify::WatchFlags::DELETE|inotify::WatchFlags::DELETE_SELF|inotify::WatchFlags::MOVE_SELF) else {continue};
                names.entry(wd).or_default().insert(name,topology);
            }
            if names.is_empty(){return None}
            Some(Self{fd:AsyncFd::new(fd).ok()?,names})
        }
        pub async fn changed(&self)->io::Result<bool>{
            loop{
                let mut ready=self.fd.readable().await?;
                let mut buf=[MaybeUninit::uninit();4096];
                let mut reader=inotify::Reader::new(self.fd.get_ref(),&mut buf);
                let mut wanted=false;let mut topology=false;
                loop{
                    match reader.next(){
                        Err(Errno::AGAIN)=>break,
                        Err(e)=>return Err(io::Error::from_raw_os_error(e.raw_os_error())),
                        Ok(e)=>{
                            if e.events().intersects(inotify::ReadFlags::QUEUE_OVERFLOW|inotify::ReadFlags::IGNORED|
                                inotify::ReadFlags::DELETE_SELF|inotify::ReadFlags::MOVE_SELF){wanted=true;topology=true}
                            else if let Some(file)=e.file_name(){
                                if let Some(&directory_changed)=self.names.get(&e.wd()).and_then(|names|names.get(file.to_bytes())){
                                    wanted=true;topology|=directory_changed;
                                }
                            }
                        }
                    }
                }
                ready.clear_ready();
                if wanted{return Ok(topology)}
            }
        }
    }
}
async fn status_wait(bound:Option<&Bound>)->Option<Result<(u64,u64),centeral_sdk::Error>>{
    match bound{
        Some(b)=>Some(b.client.desktop_status_revision(Some(b.revision),Duration::from_secs(30)).await),
        None=>std::future::pending().await
    }
}
#[cfg(target_os="linux")]
async fn filesystem_wait(watch:Option<&watch::Watch>)->io::Result<bool>{
    match watch{Some(w)=>w.changed().await,None=>std::future::pending().await}
}
#[cfg(not(target_os="linux"))]
async fn filesystem_wait(_:Option<&()>)->io::Result<bool>{std::future::pending().await}
fn event_snapshot(out:&mut impl Write,state:&State)->io::Result<()>{
    send(out,json!({"v":1,"event":"snapshot","snapshot":state.snapshot}))
}
async fn run()->io::Result<()>{
    let (tx,mut commands)=mpsc::channel(MAX_COMMANDS);
    std::thread::spawn(move||read_commands(io::stdin().lock(),tx));
    let mut output=io::BufWriter::new(io::stdout().lock());
    // Watch exact endpoint topology before initial probe: a transition
    // between setup and the query is either observed in the query or queued
    // by the filesystem watch. No duplicate unconditional startup query.
    #[cfg(target_os="linux")]
    let mut watcher=watch::Watch::new();
    #[cfg(not(target_os="linux"))]
    let mut watcher:Option<()>=None;
    let mut state=State::new();state.apply(probe().await)?;
    event_snapshot(&mut output,&state)?;
    let mut last_id=0u64;
    let mut wait_failures=0u8;
    loop{
        let mut refresh=false;let mut rebuild=false;
        tokio::select! {
            biased;
            command=commands.recv()=>{
                let Some(command)=command else{return Ok(())};
                let id=command.id.parse::<u64>().map_err(|_|io::ErrorKind::InvalidData)?;
                if id<=last_id{return Err(io::ErrorKind::InvalidData.into())}last_id=id;
                if command.op=="snapshot"{
                    state.apply(probe().await)?;
                    wait_failures=0;
                    if watcher.is_none(){
                        #[cfg(target_os="linux")]
                        {watcher=watch::Watch::new();}
                    }
                }
                send(&mut output,state.reply(&command))?;
            }
            result=filesystem_wait(watcher.as_ref())=>{
                match result{Ok(topology)=>{refresh=true;rebuild=topology;wait_failures=0},Err(_)=>{watcher=None;}}
            }
            result=status_wait(state.bound.as_ref())=>{
                match result{
                    Some(Ok(revision))=>{
                        wait_failures=0;
                        // Equal revision means the bounded long-poll expired:
                        // rearm without reading state or changing presentation.
                        refresh=state.bound.as_ref().is_some_and(|b|revision!=(b.revision,b.owner_revision));
                    }
                    Some(Err(_))=>{
                        wait_failures=wait_failures.saturating_add(1);
                        // Consecutive errors cannot cause an unbounded query
                        // loop. First errors get one bounded fresh probe of
                        // the actual endpoint; repeated failure becomes honest
                        // offline until endpoint change or explicit Refresh.
                        if wait_failures>=3{
                            if state.apply(Probe::Offline)?{event_snapshot(&mut output,&state)?;}
                        }else{refresh=true}
                    }
                    None=>unreachable!()
                }
            }
        }
        if refresh{
            let changed=state.apply(probe().await)?;
            if rebuild{
                #[cfg(target_os="linux")]
                {watcher=watch::Watch::new();}
            }
            if changed{event_snapshot(&mut output,&state)?;}
        }
    }
}
#[tokio::main(flavor="current_thread")]
pub(crate) async fn run_cli(args: Vec<std::ffi::OsString>)->std::process::ExitCode{
    if !args.into_iter().eq([std::ffi::OsString::from("--desktop-stdio-v1")]){
        return std::process::ExitCode::from(2)
    }
    match run().await{Ok(())=>std::process::ExitCode::SUCCESS,Err(_)=>std::process::ExitCode::from(1)}
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn bounded_framing_and_strict_command(){
        let mut input=io::Cursor::new(b"{\"v\":1,\"id\":\"1\",\"op\":\"snapshot\",\"generation\":\"\"}\n");
        let frame=line(&mut input).unwrap().unwrap();
        let command:Command=serde_json::from_slice(&frame).unwrap();assert!(command.valid());
        assert!(line(&mut input).unwrap().is_none());
        let mut too_long=io::Cursor::new(vec![b'a';CAP+1]);assert!(line(&mut too_long).is_err());
        let mut truncated=io::Cursor::new(b"partial");assert!(line(&mut truncated).is_err());
        let bad=b"{\"v\":1,\"id\":\"1\",\"op\":\"snapshot\",\"generation\":\"\",\"token\":\"fixture\"}";
        assert!(serde_json::from_slice::<Command>(bad).is_err());
    }
    #[test]fn no_account_actions_or_stale_owner_dispatch(){
        let mut state=State::new();state.apply(Probe::Offline).unwrap();
        assert_eq!(state.snapshot["snapshot_revision"],"1");
        assert!(!state.apply(Probe::Offline).unwrap());
        assert_eq!(state.snapshot["snapshot_revision"],"1");
        for capability in ["can_pair","can_create_account","can_join","can_sync"]{assert_eq!(state.snapshot[capability],false)}
        assert_eq!(state.snapshot["pairing"],json!([]));
        let mut cmd=Command{v:1,id:"1".into(),op:"create_account".into(),generation:state.generation(),payload:None,request_id:None,accept:None,expires_ms:None,review_revision:None};
        assert_eq!(state.reply(&cmd)["error"],"unavailable");
        cmd.generation="view-0".into();assert_eq!(state.reply(&cmd)["error"],"owner_changed");
        cmd.op="snapshot".into();assert_eq!(state.reply(&cmd)["snapshot"]["status"],"offline");
    }
    #[test]fn inventory_status_is_exact_owner_generation_and_never_implies_route(){
        let owner=Owner{account:"a".repeat(64),device:"b".repeat(64)};
        let peer=DeviceRecord{id:"c".repeat(64),name:"Peer".into(),platform:"Android".into(),added_at:1,last_seen_at:1,current:false,revoked:false};
        let metric=|account:&str,generation:u64,status:&str|->ConnectionMetricRecord{
            serde_json::from_value(json!({"account_public_key":account,"device_id":peer.id,"generation":generation,
                "route":"direct","remote_endpoint":null,"sent_frame_bytes":0,"received_frame_bytes":0,
                "sent_frames":0,"received_frames":0,"connected_elapsed_ms":1,"resource_inventory_status":status})).unwrap()
        };
        let old=metric(&owner.account,2,"incompatible");
        let current=metric(&owner.account,3,"current");
        let foreign=metric(&"d".repeat(64),4,"incompatible");
        assert_eq!(route_and_inventory(&owner,&peer,&[old.clone()]),("direct","incompatible"));
        assert_eq!(route_and_inventory(&owner,&peer,&[old.clone(),current.clone(),foreign]),("direct","current"));
        assert_eq!(route_and_inventory(&owner,&peer,&[current.clone(),current.clone()]),("unknown","unknown"));
        let mut absent=current;absent.resource_inventory_status=None;
        assert_eq!(route_and_inventory(&owner,&peer,&[old,absent]),("direct","unknown"));
        let mut self_row=peer.clone();self_row.current=true;
        assert_eq!(route_and_inventory(&owner,&self_row,&[metric(&owner.account,2,"incompatible")]),("direct","unknown"));
    }
    #[test]fn provider_owner_is_unique_current_nonrevoked_public_identity(){
        let account="a".repeat(64);
        let device=DeviceRecord{id:"b".repeat(64),name:"Device".into(),platform:"Linux".into(),added_at:1,last_seen_at:99,current:true,revoked:false};
        let owner=provider_owner(&account,&[device.clone()]).unwrap();
        assert_eq!(owner.account,account);assert_eq!(owner.device,device.id);
        assert!(provider_owner("invalid",&[device.clone()]).is_none());
        assert!(provider_owner(&account,&[device.clone(),device.clone()]).is_none());
        let mut revoked=device.clone();revoked.revoked=true;
        assert!(provider_owner(&account,&[revoked.clone()]).is_none());
        revoked.id="c".repeat(64);assert!(provider_owner(&account,&[device.clone(),revoked]).is_none());
        let mut stale=device.clone();stale.current=false;
        assert!(provider_owner(&account,&[stale.clone()]).is_none());
        assert!(provider_owner(&account,&[device.clone(),stale]).is_none());
        assert_eq!(route_and_inventory(&owner,&device,&[]),("linked","unknown"));
        let rows=presentation(&owner,&[device.clone()],&[]).unwrap();
        assert_eq!(rows[0]["route"],"linked");assert_eq!(rows[0]["sync"],"unknown");assert!(rows[0].get("last_seen_at").is_none());
        assert!(presentation(&owner,&[device.clone(),device],&[]).is_none());
    }
}

#[allow(dead_code)]
fn main() -> std::process::ExitCode { run_cli(std::env::args_os().skip(1).collect()) }
