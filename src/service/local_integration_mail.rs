//! The original MyMail account-owned resource actor, scoped to the actual
//! verified installed app/owner retained by the parent ORE1/ORE2 worker.
//! No caller app ID, arbitrary namespace, generic Request or new transport.
use super::*;
use centeral_sdk::{
    mail_owner_exchange::{MailOperation, MailResource, APP, METADATA_MAX, PLAIN_MAX, SEALED_MAX, read_operation},
    protocol::{SessionPeerRecord, SessionRecord, SessionTransport, Target},
    resource_exchange::{self, Reply},
};

const AUTH: &str = "bettermail.auth.v1";
const SYNC: &str = "bettermail.sync.v1";

fn live(io:&mut impl PasswordsTransport)->Result<(),&'static str>{
    io.check_live().map_err(|_|"Original MyMail application owner changed")
}
fn local_key(local:&str,key:&str)->bool{
    key.strip_prefix("vault-device-v2:")==Some(local)
}
fn read_key(roster:&BTreeSet<&str>,key:&str)->bool{
    matches!(key,"vault-v1"|"vault-desktop-v1")
        ||key.strip_prefix("vault-device-v2:").is_some_and(|id|roster.contains(id))
}
fn credential_value(value:&[u8])->bool{
    (46..=SEALED_MAX).contains(&value.len())&&value.starts_with(b"CTRAP1")
}
fn plain(value:&[u8])->bool{(1..=PLAIN_MAX).contains(&value.len())}

struct BoundedValue(Vec<u8>);
impl Write for BoundedValue {
    fn write(&mut self,bytes:&[u8])->std::io::Result<usize>{
        if self.0.len().checked_add(bytes.len()).is_none_or(|len|len>METADATA_MAX){
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData,"MyMail receipt exceeds bound"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self)->std::io::Result<()>{Ok(())}
}
#[derive(serde::Serialize)]
struct Metadata<'a,T>{
    result:&'static str,
    data:&'a T,
    #[serde(skip_serializing_if="Option::is_none")]
    provider_generation:Option<&'a str>,
}
fn bounded_metadata<T:serde::Serialize>(result:&'static str,data:&T,epoch:Option<&str>)
    ->Result<OwnDataReply,String>{
    if epoch.is_some_and(|e|!hex(e,64)){return Err("MyMail mobile owner changed".into());}
    let mut output=BoundedValue(Vec::new());
    serde_json::to_writer(&mut output,&Metadata{result,data,provider_generation:epoch})
        .map_err(|_|"MyMail metadata exceeds bound")?;
    Ok(OwnDataReply::Value(output.0))
}

fn exact_session<'a>(state:&'a ServiceState,id:&str,local:&str,account:&str)
    ->Result<(&'a SessionRecord,SessionPeerRecord),String>{
    // Preserve existing exclusions for internally owned transfer sessions.
    if crate::service::legacy_folder_reservations::blocks(state,APP,id)
        ||crate::service::android_upload_reservations::blocks(state,APP,id){
        return Err("Original MyMail session unavailable".into());
    }
    let session=state.sessions.iter().find(|s|s.id==id&&s.owner_app==APP)
        .ok_or("Original MyMail session unavailable")?;
    if session.status!=SessionStatus::Open||session.transport!=SessionTransport::ReliableStream
        ||!matches!(session.protocol.as_str(),AUTH|SYNC){
        return Err("Original MyMail own-device session unavailable".into());
    }
    let Some(routes)=state.session_routes.get(id) else{return Err("Original MyMail peer unavailable".into())};
    let [route]=routes.as_slice() else{return Err("Original MyMail peer ambiguous".into())};
    let peer=route.device_id.as_deref().ok_or("Original MyMail peer unavailable")?;
    if route.account_public_key!=account||peer==local||route.status!=SessionStatus::Open
        ||!active_roster(state,local)?.contains(peer){
        return Err("Original MyMail peer changed".into());
    }
    let Target::Device{device_id}= &session.target else{
        return Err("Original MyMail own-device target required".into());
    };
    if device_id.as_str()!=(if route.initiated_by_local{peer}else{local}){
        return Err("Original MyMail session target changed".into());
    }
    Ok((session,SessionPeerRecord{session_id:id.into(),account_public_key:account.into(),
        device_id:peer.into(),initiated_by_local:route.initiated_by_local}))
}

impl OwnDataExchange {
    fn require_mail(&self)->Result<(),String>{
        if self.owner.descriptor.namespace()!=APP||!self.owner.descriptor.known_mail(){
            return Err("Original MyMail application owner unavailable".into());
        }
        Ok(())
    }
    // Shared typed enrollment hook uses the same exact response envelope and
    // actual Android epoch. Original review identity remains inside its DTO.
    pub(super) fn mail_metadata<T:serde::Serialize>(&self,result:&'static str,data:&T)->Result<OwnDataReply,String>{
        self.require_mail()?;
        bounded_metadata(result,data,self.owner.mobile_epoch.as_deref())
    }
    async fn mail_devices(&self,io:&mut impl PasswordsTransport)->Result<OwnDataReply,String>{
        let state=self.service.state.lock().await;
        let _owner=admit(&self.service,&state,APP)?;
        live(io)?;
        active_roster(&state,&self.local)?;
        if state.devices.len()>256{return Err("MyMail device list exceeds bound".into());}
        self.mail_metadata("devices",&state.devices)
    }
    async fn mail_session(&self,id:&str,peer_only:bool,io:&mut impl PasswordsTransport)->Result<OwnDataReply,String>{
        let state=self.service.state.lock().await;
        let _owner=admit(&self.service,&state,APP)?;
        live(io)?;
        let (session,peer)=exact_session(&state,id,&self.local,&self.owner.account)?;
        if peer_only{self.mail_metadata("session_peer",&peer)}
        else{self.mail_metadata("session",session)}
    }
    async fn mail_get(&self,r:MailResource,key:String,io:&mut impl PasswordsTransport)->Result<OwnDataReply,String>{
        if r==MailResource::Credentials{
            let state=self.service.state.lock().await;
            let _owner=admit(&self.service,&state,APP)?;
            live(io)?;
            if !read_key(&active_roster(&state,&self.local)?,&key){
                return Err("Original MyMail credential reader unavailable".into());
            }
        }
        // The parent retained historical roster is rechecked by the actual
        // conditional read admission (not only this initial check).
        let reply=self.execute(OwnDataOperation::Get{id:r.id().into(),key},io).await?;
        match reply{
            OwnDataReply::Value(bytes) if match r{
                MailResource::Credentials=>credential_value(&bytes),
                MailResource::Settings=>bytes.len()<=PLAIN_MAX
            }=>Ok(OwnDataReply::Value(bytes)),
            OwnDataReply::Absent=>Ok(OwnDataReply::Absent),
            OwnDataReply::Unknown=>Ok(OwnDataReply::Unknown),
            _=>Err("MyMail stored value exceeds exact bounds".into()),
        }
    }
    async fn mail_execute(&self,op:MailOperation,io:&mut impl PasswordsTransport)->Result<OwnDataReply,String>{
        self.require_mail()?;
        match op {
            MailOperation::RegisterApp=>self.mail_register_app_bound(io).await,
            MailOperation::RegisterResource(r)=>self.execute(OwnDataOperation::Register{id:r.id().into(),label:r.label().into()},io).await,
            MailOperation::Get(r,key)=>self.mail_get(r,key,io).await,
            MailOperation::Put(r,key,value)=>{
                if r==MailResource::Credentials&&(!local_key(&self.local,&key)||!credential_value(&value)){
                    return Err("Original MyMail credential writer unavailable".into());
                }
                self.mutate(r.id(),KvMutation::Put{key,value},io).await
            }
            MailOperation::SeedCredentials(key,value)=>{
                if !local_key(&self.local,&key)||!credential_value(&value){
                    return Err("Original MyMail first credential writer unavailable".into());
                }
                let target=self.target(MailResource::Credentials.id()).await?;
                match self.service.conditional_kv_seed_empty_owned(APP,target,KvMutation::Put{key,value},||io.check_live().is_ok()).await{
                    Response::KvMutation(KvMutationOutcome::Applied{..})=>Ok(OwnDataReply::Applied),
                    Response::KvMutation(KvMutationOutcome::Rejected{..})=>Err("Original MyMail credential history is not empty or owner changed".into()),
                    _=>Ok(OwnDataReply::Unknown),
                }
            }
            MailOperation::Seal(value)=>{
                if !plain(&value){return Err("MyMail credentials exceed bound".into());}
                let reply=self.crypt(MailResource::Credentials.id(),value,true,io).await?;
                match reply{
                    OwnDataReply::Value(bytes) if credential_value(&bytes)=>Ok(OwnDataReply::Value(bytes)),
                    _=>Err("MyMail sealed credential receipt invalid".into()),
                }
            }
            MailOperation::Open(value)=>{
                if !credential_value(&value){return Err("MyMail encrypted credentials invalid".into());}
                let reply=self.crypt(MailResource::Credentials.id(),value,false,io).await?;
                match reply{
                    OwnDataReply::Value(bytes) if plain(&bytes)=>Ok(OwnDataReply::Value(bytes)),
                    _=>Err("MyMail opened credential receipt invalid".into()),
                }
            }
            MailOperation::Devices|MailOperation::AppDataDevices=>self.mail_devices(io).await,
            MailOperation::Session(id)=>self.mail_session(&id,false,io).await,
            MailOperation::SessionPeer(id)=>self.mail_session(&id,true,io).await,
            // No production reviewed enrollment authority exists. Keep this
            // dormant operation fail-closed without reading/minting a grant.
            MailOperation::Enrollment(_)=>Err("MyMail enrollment capability unavailable".into()),
        }
    }

    pub(in crate::service) async fn serve_mail_confirmed(self,io:&mut impl PasswordsTransport)->Result<(),String>{
        self.require_mail()?;
        let op=read_operation(io)?;
        // Operation-specific output cap. A malformed historical record cannot
        // make the client allocate a larger reply or accept another status.
        let maximum=match &op{
            MailOperation::Get(MailResource::Credentials,_)|MailOperation::Seal(_)=>SEALED_MAX,
            MailOperation::Get(MailResource::Settings,_)|MailOperation::Open(_)=>PLAIN_MAX,
            MailOperation::Devices|MailOperation::AppDataDevices|MailOperation::Session(_)
                |MailOperation::SessionPeer(_)|MailOperation::Enrollment(_)=>METADATA_MAX,
            _=>0,
        };
        self.verify().await?;
        live(io)?;
        let response=self.mail_execute(op,io).await;
        live(io)?;
        self.verify().await?;
        let reply=match response{
            Ok(OwnDataReply::Applied)=>Reply::Applied,
            Ok(OwnDataReply::Absent)=>Reply::Absent,
            Ok(OwnDataReply::Value(value))=>Reply::Value(value),
            Ok(OwnDataReply::Unknown)=>return Err("Original MyMail operation outcome unknown".into()),
            Err(_)=>Reply::Rejected,
        };
        resource_exchange::write_reply_bounded(io,&reply,maximum)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn original_vault_keys_and_active_writers_are_exact(){
        let local="b".repeat(64);let peer="c".repeat(64);let foreign="d".repeat(64);
        let roster=BTreeSet::from([local.as_str(),peer.as_str()]);
        assert!(read_key(&roster,"vault-v1")&&read_key(&roster,"vault-desktop-v1"));
        assert!(read_key(&roster,&format!("vault-device-v2:{peer}")));
        assert!(!read_key(&roster,&format!("vault-device-v2:{foreign}")));
        assert!(local_key(&local,&format!("vault-device-v2:{local}")));
        assert!(!local_key(&local,&format!("vault-device-v2:{peer}")));
        assert!(!local_key(&local,"vault-v1"));
        assert_eq!(MailResource::Credentials.id(),"account-only-v1:bettermail-credentials");
        assert_eq!(MailResource::Settings.id(),"account-only-v1:bettermail-settings");
    }
    #[test]
    fn metadata_retains_original_dto_and_actual_mobile_epoch(){
        let data=serde_json::json!({"id":"fixture"});
        let epoch="e".repeat(64);
        let OwnDataReply::Value(bytes)=bounded_metadata("session",&data,Some(&epoch)).unwrap()else{panic!()};
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            serde_json::json!({"result":"session","data":data,"provider_generation":epoch}));
        let OwnDataReply::Value(bytes)=bounded_metadata("session",&data,None).unwrap()else{panic!()};
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            serde_json::json!({"result":"session","data":data}));
        assert!(bounded_metadata("session",&"a".repeat(METADATA_MAX),None).is_err());
        assert!(bounded_metadata("session",&data,Some("fabricated")).is_err());
    }
    struct Live{checks:usize,retire_at:Option<usize>}
    impl Read for Live{
        fn read(&mut self,_:&mut [u8])->std::io::Result<usize>{unreachable!("direct actor fixture")}
    }
    impl Write for Live{
        fn write(&mut self,_:&[u8])->std::io::Result<usize>{unreachable!("direct actor fixture")}
        fn flush(&mut self)->std::io::Result<()>{unreachable!("direct actor fixture")}
    }
    impl PasswordsTransport for Live{
        fn check_live(&mut self)->std::io::Result<()>{
            self.checks+=1;
            if self.retire_at==Some(self.checks){Err(std::io::Error::other("Original fixture owner retired"))}else{Ok(())}
        }
    }
    fn living()->Live{Live{checks:0,retire_at:None}}
    fn device(id:u8,current:bool,revoked:bool)->DeviceRecord{
        DeviceRecord{id:char::from(id).to_string().repeat(64),name:"Fixture device".into(),platform:"test".into(),
            added_at:1,last_seen_at:1,current,revoked}
    }
    #[tokio::test(flavor="multi_thread",worker_threads=2)]
    async fn actual_mail_actor_preserves_historical_cipher_and_excludes_revoked_writers(){
        use futures::FutureExt;
        use std::panic::AssertUnwindSafe;
        let dir=tempfile::tempdir().unwrap();
        let service=CenteralService::open_with_state_key(dir.path().to_path_buf(),Some([7;32])).unwrap();
        let checked=AssertUnwindSafe(async{
            let account="a".repeat(64);let local="b".repeat(64);let peer="c".repeat(64);
            service.set_local_public_key(account.clone()).await.unwrap();
            {
                let mut state=service.state.lock().await;
                state.current_device_id=local.clone();
                state.devices=vec![device(b'b',true,false),device(b'c',false,false),device(b'd',false,true)];
                service.persist(&state).unwrap();
            }
            let actor=open_descriptor(service.clone(),account.clone(),OwnDataDescriptor::mail(),Some("e".repeat(64))).await.unwrap();
            assert!(service.state.lock().await.apps.is_empty());
            assert!(service.state.lock().await.resources.is_empty());
            let mut precommit=Live{checks:0,retire_at:Some(2)};
            assert!(actor.mail_execute(MailOperation::RegisterApp,&mut precommit).await.is_err());
            assert!(service.state.lock().await.apps.is_empty());
            assert!(matches!(actor.mail_execute(MailOperation::RegisterApp,&mut living()).await.unwrap(),OwnDataReply::Applied));
            for resource in [MailResource::Credentials,MailResource::Settings]{
                assert!(matches!(actor.mail_execute(MailOperation::RegisterResource(resource),&mut living()).await.unwrap(),OwnDataReply::Applied));
            }
            {
                let state=service.state.lock().await;
                let app=state.apps.iter().find(|row|row.id==APP).unwrap();
                assert_eq!(app.display_name,"BetterMail");
                assert_eq!(app.protocols,[AUTH,SYNC]);
                assert_eq!(state.resources.len(),2);
            }
            let fixture=b"natural fixture only (no login data)";
            let OwnDataReply::Value(cipher)=actor.mail_execute(MailOperation::Seal(fixture.to_vec()),&mut living()).await.unwrap()else{panic!()};
            assert!(credential_value(&cipher));
            // Existing AAD/key derivation remains the historical resource's
            // account data key, not another mailbox envelope or channel.
            let prior_key=derive_app_data_key(&[7;32],APP,MailResource::Credentials.id());
            assert_eq!(open_app_data(&prior_key,cipher.clone()).unwrap(),fixture);
            let local_key=format!("vault-device-v2:{local}");
            let mut seed_cancel=Live{checks:0,retire_at:Some(2)};
            assert!(actor.mail_execute(MailOperation::SeedCredentials(local_key.clone(),cipher.clone()),&mut seed_cancel).await.is_err());
            assert!(matches!(actor.mail_execute(MailOperation::SeedCredentials(local_key.clone(),cipher.clone()),&mut living()).await.unwrap(),OwnDataReply::Applied));
            let before_seed_retry=service.state.lock().await.kv_revision_sequences.clone();
            assert!(actor.mail_execute(MailOperation::SeedCredentials(local_key.clone(),cipher.clone()),&mut living()).await.is_err());
            assert_eq!(service.state.lock().await.kv_revision_sequences,before_seed_retry);
            let OwnDataReply::Value(stored)=actor.mail_execute(MailOperation::Get(MailResource::Credentials,local_key.clone()),&mut living()).await.unwrap()else{panic!()};
            assert_eq!(stored,cipher);
            let OwnDataReply::Value(opened)=actor.mail_execute(MailOperation::Open(stored),&mut living()).await.unwrap()else{panic!()};
            assert_eq!(opened,fixture);
            assert!(actor.mail_execute(MailOperation::Put(MailResource::Credentials,format!("vault-device-v2:{peer}"),cipher.clone()),&mut living()).await.is_err());
            assert!(actor.mail_execute(MailOperation::Get(MailResource::Credentials,format!("vault-device-v2:{}","d".repeat(64))),&mut living()).await.is_err());
            assert!(matches!(actor.mail_execute(MailOperation::Put(MailResource::Settings,"theme".into(),b"2".to_vec()),&mut living()).await.unwrap(),OwnDataReply::Applied));
            let OwnDataReply::Value(bytes)=actor.mail_execute(MailOperation::Devices,&mut living()).await.unwrap()else{panic!()};
            let decoded:serde_json::Value=serde_json::from_slice(&bytes).unwrap();
            assert_eq!(decoded["provider_generation"],"e".repeat(64));
            assert_eq!(decoded["data"].as_array().unwrap().len(),3);
            // Actual session and route tables, not caller-supplied metadata.
            let id="owned-mail-fixture";
            {
                let mut state=service.state.lock().await;
                state.sessions.push(SessionRecord{id:id.into(),owner_app:APP.into(),target:Target::Device{device_id:peer.clone()},
                    protocol:AUTH.into(),transport:SessionTransport::ReliableStream,status:SessionStatus::Open,
                    metadata:BTreeMap::new(),created_at:1});
                state.session_routes.insert(id.into(),vec![SessionRoute{controlled:None,account_public_key:account.clone(),
                    device_id:Some(peer.clone()),initiated_by_local:true,status:SessionStatus::Open}]);
            }
            let OwnDataReply::Value(bytes)=actor.mail_execute(MailOperation::SessionPeer(id.into()),&mut living()).await.unwrap()else{panic!()};
            let decoded:serde_json::Value=serde_json::from_slice(&bytes).unwrap();
            assert_eq!(decoded["data"]["device_id"],peer);
            assert_eq!(decoded["data"]["account_public_key"],account);
            assert_eq!(decoded["data"]["initiated_by_local"],true);
            assert!(matches!(actor.mail_execute(MailOperation::Session(id.into()),&mut living()).await,Ok(OwnDataReply::Value(_))));
            {
                let mut state=service.state.lock().await;
                state.session_routes.get_mut(id).unwrap()[0].account_public_key="f".repeat(64);
            }
            assert!(actor.mail_execute(MailOperation::SessionPeer(id.into()),&mut living()).await.is_err());
            {
                let mut state=service.state.lock().await;
                state.session_routes.get_mut(id).unwrap()[0].account_public_key=account.clone();
                state.sessions.iter_mut().find(|s|s.id==id).unwrap().target=Target::Device{device_id:local.clone()};
            }
            assert!(actor.mail_execute(MailOperation::Session(id.into()),&mut living()).await.is_err());
            {
                let mut state=service.state.lock().await;
                state.session_routes.remove(id);
                state.sessions.retain(|s|s.id!=id);
            }
            let OwnDataReply::Value(replacement)=actor.mail_execute(MailOperation::Seal(b"distinct fixture".to_vec()),&mut living()).await.unwrap()else{panic!()};
            let before=service.state.lock().await.kv_revision_sequences.clone();
            let mut cancelled=Live{checks:0,retire_at:Some(1)};
            let change=actor.mail_execute(MailOperation::Put(MailResource::Credentials,local_key.clone(),replacement.clone()),&mut cancelled).await;
            assert!(!matches!(change,Ok(OwnDataReply::Applied)));
            {
                let mut state=service.state.lock().await;
                assert_eq!(state.kv_revision_sequences,before);
                state.devices.iter_mut().find(|row|row.id==peer).unwrap().revoked=true;
                service.persist(&state).unwrap();
            }
            assert!(actor.mail_execute(MailOperation::Get(MailResource::Credentials,local_key.clone()),&mut living()).await.is_err());
            assert!(!matches!(actor.mail_execute(MailOperation::Put(MailResource::Credentials,local_key,replacement),&mut living()).await,Ok(OwnDataReply::Applied)));
            assert_eq!(service.state.lock().await.kv_revision_sequences,before);
        }).catch_unwind().await;
        service.local_integrations.shutdown().await.unwrap();
        service.controlled.stop();
        service.relay_tasks.close();
        service.pairing_invite_tasks.close();
        service.controlled.join().await;
        service.relay_tasks.shutdown().await;
        service.pairing_invite_tasks.shutdown().await;
        service.backends.shutdown().await.unwrap();
        if let Err(error)=checked{std::panic::resume_unwind(error);}
    }

}

#[cfg(all(test,target_os="linux"))]
#[path="local_integration_mail_actual_tests.rs"]
mod actual_tests;
