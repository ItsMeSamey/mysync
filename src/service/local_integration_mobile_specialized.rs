//! Installed verified typed roles share ORE2 account/device/epoch and
//! actual existing actors. No caller-selected app or new SAF grant.
use super::{super::*,own_data,LocalIntegrationController,LocalPackagePrincipal,PasswordsTransport};
use centeral_sdk::resource_exchange::{self,IDENTITY_ONLY,CONTROL_PORTABLE,FOLDER_REQUEST,FOLDER_HOST,REVIEWED_FOLDER,MAIL_OWNER};
use std::sync::Arc;
const SUITE_SIGNER:&str="3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum MobileSpecializedKind{MyFm,Control,Mail}
impl MobileSpecializedKind{
    fn checked(principal:&LocalPackagePrincipal)->Result<Self,String>{
        if !principal.valid()||principal.uid==0||principal.signer_sha256.as_slice()!=[SUITE_SIGNER]{
            return Err("Original installed application identity unavailable".into());
        }
        match principal.package_name.as_str(){
            "app.itsmesamey.myfm"=>Ok(Self::MyFm),
            "app.smallthingz.control"=>Ok(Self::Control),
            "app.itsmesamey.mymail"=>Ok(Self::Mail),
            _=>Err("Original installed specialized application unavailable".into()),
        }
    }
}
pub trait MobileSpecializedTransport:super::super::desktop_folder_rw::FolderTransport+own_data::ControlRetainedTransport{
    fn configure_mobile_role(&mut self,mode:u8)->std::io::Result<()>;
}
pub struct MobileSpecializedExchange{
    service:CenteralService,principal:LocalPackagePrincipal,kind:MobileSpecializedKind,
    account:String,local:String,mobile_epoch:String,provider:Arc<str>,generation:Option<String>,
}
impl LocalIntegrationController{
    pub async fn open_mobile_specialized(&self,account:String,principal:LocalPackagePrincipal,
        mobile_epoch:String,expected:MobileSpecializedKind)->Result<MobileSpecializedExchange,String>{
        let kind=MobileSpecializedKind::checked(&principal)?;
        if kind!=expected||!exact_id(&account)||!exact_id(&mobile_epoch){return Err("Original installed specialized owner changed".into());}
        let service=self.service(false).map_err(|_|"Original mobile Provider unavailable")?.clone();
        let (local,generation)={
            let state=service.state.lock().await;
            let local=exact_current(&service,&state,&account)?.to_owned();
            let generation=state.session_write_generation.as_ref().and_then(|g|g.current_for(&service.provider_write_generation)).map(str::to_owned);
            (local,generation)
        };
        Ok(MobileSpecializedExchange{provider:service.provider_write_generation.clone(),service,principal,kind,account,local,mobile_epoch,generation})
    }
}
fn exact_id(value:&str)->bool{value.len()==64&&value.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))}
fn exact_current<'a>(service:&CenteralService,state:&'a ServiceState,account:&str)->Result<&'a str,String>{
    if service.local_integrations.admission_closed()||state.local_public_key!=account||!exact_id(&state.current_device_id){
        return Err("Original mobile Provider account changed".into());
    }
    let mut current=state.devices.iter().filter(|d|d.current);
    if !current.next().is_some_and(|d|!d.revoked&&d.id==state.current_device_id)||current.next().is_some(){
        return Err("Original mobile local device changed".into());
    }
    Ok(&state.current_device_id)
}
impl MobileSpecializedExchange{
    async fn verify(&self)->Result<(),String>{
        let state=self.service.state.lock().await;
        if !Arc::ptr_eq(&self.provider,&self.service.provider_write_generation)
            ||exact_current(&self.service,&state,&self.account)?!=self.local
            ||state.session_write_generation.as_ref().and_then(|g|g.current_for(&self.service.provider_write_generation))!=self.generation.as_deref(){
            return Err("Original mobile specialized Provider owner changed".into());
        }
        Ok(())
    }
    pub async fn serve(self,io:&mut impl MobileSpecializedTransport)->Result<(),String>{
        let closed=|_|"Original installed resource owner retired";
        self.verify().await?;io.check_live().map_err(closed)?;
        resource_exchange::write_android_identity(io,&self.account,&self.local,&self.mobile_epoch)?;
        let allowed=match self.kind{
            MobileSpecializedKind::MyFm=>&[FOLDER_REQUEST,FOLDER_HOST,REVIEWED_FOLDER][..],
            MobileSpecializedKind::Control=>&[CONTROL_PORTABLE][..],
            MobileSpecializedKind::Mail=>&[MAIL_OWNER][..],
        };
        let mode=resource_exchange::read_android_confirmation_mode_checked(io,allowed,&self.account,&self.mobile_epoch,|original|original.check_live().map_err(closed))?;
        self.verify().await?;io.check_live().map_err(closed)?;
        if mode==IDENTITY_ONLY{return Ok(());}
        io.configure_mobile_role(mode).map_err(closed)?;
        self.verify().await?;io.check_live().map_err(closed)?;
        match self.kind{
            MobileSpecializedKind::MyFm=>{
                let hosts=self.service.desktop_folder_hosts.clone();
                if mode==FOLDER_HOST{
                    return super::super::desktop_folder_rw::serve_mobile_host(self.service,io,self.account,self.local,self.mobile_epoch,&hosts).await;
                }
                super::super::desktop_folder_rw::serve_native(self.service,io,mode,self.account,self.local,&hosts).await
            }
            MobileSpecializedKind::Control=>{
                let exchange=own_data::open_control_android(self.service.clone(),&self.principal,self.account.clone(),self.mobile_epoch.clone()).await?;
                if exchange.original_identity()!=(self.account.as_str(),self.local.as_str()){return Err("Original Control installed owner changed".into());}
                self.verify().await?;io.check_live().map_err(closed)?;
                exchange.serve_control_confirmed(io,false).await
            }
            MobileSpecializedKind::Mail=>{
                let exchange=own_data::open_mail_android(self.service.clone(),&self.principal,self.account.clone(),self.mobile_epoch.clone()).await?;
                if exchange.original_identity()!=(self.account.as_str(),self.local.as_str()){return Err("Original MyMail installed owner changed".into());}
                self.verify().await?;io.check_live().map_err(closed)?;
                // Existing credentials/settings and explicit first seed use
                // precisely the same guarded actor, not a mobile plaintext copy.
                exchange.serve_mail_confirmed(io).await
            }
        }
    }
}


#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn exact_installed_mail_owner_distinct_from_generic_and_other_roles(){
        let mut principal=LocalPackagePrincipal{package_name:"app.itsmesamey.mymail".into(),uid:10388,signer_sha256:vec![SUITE_SIGNER.into()]};
        assert_eq!(MobileSpecializedKind::checked(&principal).unwrap(),MobileSpecializedKind::Mail);
        assert!(own_data::OwnDataDescriptor::from_principal(&principal).is_err());
        principal.uid=0;assert!(MobileSpecializedKind::checked(&principal).is_err());principal.uid=10388;
        principal.signer_sha256=vec!["a".repeat(64)];
        assert!(MobileSpecializedKind::checked(&principal).is_err());
        principal.signer_sha256=vec![SUITE_SIGNER.into()];
        principal.package_name="app.smallthingz.bettermail".into();
        assert!(MobileSpecializedKind::checked(&principal).is_err());
        principal.package_name="app.itsmesamey.myfm".into();
        assert_eq!(MobileSpecializedKind::checked(&principal).unwrap(),MobileSpecializedKind::MyFm);
        principal.package_name="dev.myfm".into();
        assert!(MobileSpecializedKind::checked(&principal).is_err());
        principal.package_name="app.smallthingz.control".into();
        assert_eq!(MobileSpecializedKind::checked(&principal).unwrap(),MobileSpecializedKind::Control);
        principal.package_name="app.smallthingz.foreign".into();
        assert!(MobileSpecializedKind::checked(&principal).is_err());
    }
}


// ORE2-only verified selected IME: desktop ORE1 mode4 offer remains
// unchanged. This local framing never exposes a loopback port or peer route.
#[cfg(feature="typed-keyboard-broker")]
pub trait MobileKeyboardTransport:PasswordsTransport{
    fn keyboard_retirement(&self)->std::io::Result<impl std::future::Future<Output=std::io::Result<()>>+'_>;
    fn adopt_keyboard_payload(&mut self)->std::io::Result<super::super::RetainedLocalFdDuplex>;
}
#[cfg(feature="typed-keyboard-broker")]
pub struct MobileKeyboardExchange{
    service:CenteralService,fence:super::keyboard::KeyboardCallFence,
    account:String,local:String,mobile_epoch:String,provider:Arc<str>,generation:Option<String>,
}
#[cfg(feature="typed-keyboard-broker")]
impl LocalIntegrationController{
    pub async fn open_mobile_keyboard(&self,account:String,principal:LocalPackagePrincipal,mobile_epoch:String,
        revision:u64,lease:u64,selection_epoch:u64)->Result<MobileKeyboardExchange,String>{
        if !principal.valid()||principal.uid==0||principal.package_name!="app.itsmesamey.mykb"
            ||principal.signer_sha256.as_slice()!=[SUITE_SIGNER]||!exact_id(&account)||!exact_id(&mobile_epoch)
            ||revision==0||lease==0||selection_epoch==0{
            return Err("Original installed keyboard owner changed".into());
        }
        let service=self.service(false).map_err(|_|"Original mobile Provider unavailable")?.clone();
        let fence=super::keyboard::KeyboardCallFence{account:account.clone(),principal,revision,lease};
        let (local,generation)={
            let state=service.state.lock().await;
            let local=exact_current(&service,&state,&account)?.to_owned();
            super::keyboard::check_installed_fence(&service,&state,&fence)?;
            let generation=state.session_write_generation.as_ref().and_then(|g|g.current_for(&service.provider_write_generation)).map(str::to_owned);
            (local,generation)
        };
        Ok(MobileKeyboardExchange{provider:service.provider_write_generation.clone(),service,fence,account,local,mobile_epoch,generation})
    }
}
#[cfg(feature="typed-keyboard-broker")]
impl MobileKeyboardExchange{
    async fn verify(&self)->Result<(),String>{
        let state=self.service.state.lock().await;
        if !Arc::ptr_eq(&self.provider,&self.service.provider_write_generation)
            ||exact_current(&self.service,&state,&self.account)?!=self.local
            ||state.session_write_generation.as_ref().and_then(|g|g.current_for(&self.service.provider_write_generation))!=self.generation.as_deref(){
            return Err("Original installed keyboard Provider owner changed".into());
        }
        super::keyboard::check_installed_fence(&self.service,&state,&self.fence)
    }
    pub async fn serve(self,io:&mut impl MobileKeyboardTransport)->Result<(),String>{
        use centeral_sdk::resource_exchange::KEYBOARD_OFFER;
        use std::io::{Read,Write};
        let closed=|_|"Original installed keyboard owner retired";
        self.verify().await?;io.check_live().map_err(closed)?;
        resource_exchange::write_android_identity(io,&self.account,&self.local,&self.mobile_epoch)?;
        let mode=resource_exchange::read_android_confirmation_mode_checked(io,&[KEYBOARD_OFFER],&self.account,&self.mobile_epoch,
            |original|original.check_live().map_err(closed))?;
        self.verify().await?;io.check_live().map_err(closed)?;
        if mode==IDENTITY_ONLY{return Ok(());}
        let mut op=[0u8;1];io.read_exact(&mut op).map_err(closed)?;
        if !matches!(op[0],1|2){io.write_all(&[0]).map_err(closed)?;io.flush().map_err(closed)?;return Ok(());}
        if op[0]==1{
            // The complete one-shot Wake must end before any effect.
            let mut extra=[0u8;1];
            if io.read(&mut extra).map_err(closed)?!=0{return Err("Unexpected installed keyboard wake bytes".into());}
            self.verify().await?;io.check_live().map_err(closed)?;
            let outcome={
                let retired=io.keyboard_retirement().map_err(closed)?;
                tokio::pin!(retired);
                tokio::select!{biased;
                    _=&mut retired=>return Err("Original installed keyboard owner retired".into()),
                    result=self.service.wake_keyboard_forward_for(self.fence.clone())=>result,
                }
            };
            // Once native wake starts, failure cannot prove no remote effect.
            outcome?;self.verify().await?;io.check_live().map_err(closed)?;
            io.write_all(&[1]).map_err(closed)?;io.flush().map_err(closed)?;
            return Ok(());
        }
        self.verify().await?;io.check_live().map_err(closed)?;
        let ready={
            let retired=io.keyboard_retirement().map_err(closed)?;
            tokio::pin!(retired);
            tokio::select!{biased;
                _=&mut retired=>return Err("Original installed keyboard owner retired".into()),
                result=self.service.prepare_keyboard_descriptor_for(self.fence.clone())=>result?,
            }
        };
        let proof=ready.proof;let handoff=ready.handoff;let finished=ready.finished;
        // No raw bytes are consumed before the authenticated Ready proof;
        // no port, extra listener, or second socket. If final owner or local
        // disclosure fails, drop the exact unclaimed handoff and await cleanup.
        let payload=async{
            self.verify().await?;io.check_live().map_err(closed)?;
            io.write_all(&[1]).map_err(closed)?;
            io.write_all(proof.as_ascii()).map_err(closed)?;
            io.flush().map_err(closed)?;
            self.verify().await?;io.check_live().map_err(closed)?;
            io.adopt_keyboard_payload().map_err(|_|"Original installed keyboard descriptor unavailable".to_owned())
        }.await;
        drop(proof);
        match payload{
            Ok(payload)=>{if handoff.send(payload).is_err(){let _=finished.await;return Err("Original keyboard peer retired".into());}}
            Err(error)=>{drop(handoff);let _=finished.await;return Err(error);}
        }
        // Completion is transport settlement only. TLS/app ACK remains
        // on this original raw PFD, never appended as a control status.
        finished.await.map_err(|_|"Original keyboard settlement unavailable")?
    }
}

// Trusted in-process installed Provider FGS observer, never an external
// caller package/peer/operation selector. Holds exact original service epoch.
pub struct MobileFolderDemandOwner{
    service:CenteralService,owner:super::super::desktop_folder_rw::Owner,
    epoch:String,provider:Arc<str>,generation:Option<String>,
}
impl LocalIntegrationController{
    pub async fn open_mobile_folder_demand(&self,account:String,epoch:String)->Result<MobileFolderDemandOwner,String>{
        if !exact_id(&account)||!exact_id(&epoch){return Err("Original folder demand owner invalid".into());}
        let service=self.service(false).map_err(|_|"Original mobile Provider unavailable")?.clone();
        let (local,generation)={
            let state=service.state.lock().await;
            let local=exact_current(&service,&state,&account)?.to_owned();
            let generation=state.session_write_generation.as_ref().and_then(|g|g.current_for(&service.provider_write_generation)).map(str::to_owned);
            (local,generation)
        };
        Ok(MobileFolderDemandOwner{provider:service.provider_write_generation.clone(),service,
            owner:super::super::desktop_folder_rw::Owner{account,local},epoch,generation})
    }
}
impl MobileFolderDemandOwner{
    fn verify_locked(&self,state:&ServiceState)->bool{
        Arc::ptr_eq(&self.provider,&self.service.provider_write_generation)
            &&exact_current(&self.service,state,&self.owner.account).is_ok_and(|local|local==self.owner.local)
            &&state.session_write_generation.as_ref().and_then(|g|g.current_for(&self.service.provider_write_generation))==self.generation.as_deref()
    }
    pub async fn attach(&self,observer:&str)->bool{
        let state=self.service.state.lock().await;
        self.verify_locked(&state)&&self.service.desktop_folder_hosts.mobile_demand.attach_observer(&self.owner,&self.epoch,observer)
    }
    pub fn retire(&self,observer:&str)->bool{
        // Retire only the captured original observer even if the provider
        // owner changed; no read, wake, or successor lookup on cleanup.
        self.service.desktop_folder_hosts.mobile_demand.retire_observer(&self.epoch,observer)
    }
    pub async fn next_json(&self,observer:&str)->Result<String,String>{
        {
            let state=self.service.state.lock().await;
            if !self.verify_locked(&state){return Ok(String::new());}
        }
        let event=self.service.desktop_folder_hosts.mobile_demand.next(&self.service,&self.owner,&self.epoch,observer).await?;
        let state=self.service.state.lock().await;
        if !self.verify_locked(&state){return Ok(String::new());}
        use super::super::desktop_folder_rw::mobile_demand::DemandEvent;
        Ok(match event{
            None=>String::new(),
            Some(DemandEvent::Start{identity,remaining_millis})=>serde_json::json!({"kind":"start","token":identity.token,
                "account":identity.account,"local":identity.local,"epoch":identity.epoch,"remaining_millis":remaining_millis}).to_string(),
            Some(DemandEvent::Retire{identity})=>serde_json::json!({"kind":"retire","token":identity.token,
                "account":identity.account,"local":identity.local,"epoch":identity.epoch}).to_string(),
        })
    }
    pub async fn current(&self,observer:&str,token:&str)->bool{
        let state=self.service.state.lock().await;
        self.verify_locked(&state)&&self.service.desktop_folder_hosts.mobile_demand.current(
            &self.service,&state,&self.owner,&self.epoch,observer,token,std::time::Instant::now())
    }
    pub async fn finish(&self,observer:&str,token:&str,result:&str)->bool{
        {
            let state=self.service.state.lock().await;
            if !self.verify_locked(&state){return false;}
        }
        use super::super::desktop_folder_rw::mobile_demand::DemandResult;
        let result=match result{
            "claimed"=>DemandResult::Claimed,"no_grants"=>DemandResult::NoGrants,"refused"=>DemandResult::Refused,
            "unknown"=>DemandResult::Unknown,"retired"=>DemandResult::Retired,_=>return false,
        };
        self.service.desktop_folder_hosts.mobile_demand.finish(&self.service,&self.owner,&self.epoch,observer,token,result).await
    }
}
