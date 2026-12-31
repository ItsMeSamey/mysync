//! Shared installed-service resource transport. Java transfers its actual
//! PFD once, never supplies a raw caller-selected fd or a remote app id.
//! No payload arrays through JNI and no idle polling or independent listener.
use centeral::service::{LocalFdRetirement,PasswordsTransport,RetainedLocalFd};
use centeral_sdk::resource_deadline::RetainedResourceRole;
use jni::{Env,jni_sig,jni_str,objects::JObject,refs::Reference};
use std::{collections::BTreeMap,io::{self,Read,Write},os::{fd::{FromRawFd,OwnedFd},unix::net::UnixStream},
    sync::{Arc,Mutex},time::Instant};

const MAX_SPECIALIZED:usize=16;
static ORIGINALS:Mutex<BTreeMap<String,Arc<LocalFdRetirement>>>=Mutex::new(BTreeMap::new());
fn valid_token(token:&str)->bool{
    token.len()==32&&token.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))
}
fn closed()->io::Error{io::Error::new(io::ErrorKind::PermissionDenied,"Original installed resource owner retired")}
struct Slot{token:String,original:Arc<LocalFdRetirement>}
impl Slot{
    fn register(token:String,original:Arc<LocalFdRetirement>)->Result<Self,String>{
        if !valid_token(&token){return Err("Original installed resource token invalid".into());}
        let mut slots=ORIGINALS.lock().map_err(|_|"Original installed resource registry unavailable")?;
        if slots.len()>=MAX_SPECIALIZED||slots.contains_key(&token){return Err("Original installed resource slots busy".into());}
        slots.insert(token.clone(),original.clone());
        Ok(Self{token,original})
    }
}
impl Drop for Slot{
    fn drop(&mut self){
        if let Ok(mut slots)=ORIGINALS.lock(){
            if slots.get(&self.token).is_some_and(|owner|Arc::ptr_eq(owner,&self.original)){
                slots.remove(&self.token);
            }
        }
    }
}
/// Cheap exact native cancellation callback, no join or Binder reentry.
/// Owner token and original socket are never replaced or looked up by UID.
pub(super) fn retire_token(token:&str){
    if !valid_token(token){return;}
    let original=ORIGINALS.lock().ok().and_then(|slots|slots.get(token).cloned());
    if let Some(original)=original{original.retire();}
}
fn current(env:&mut Env<'_>,callback:&JObject<'_>)->io::Result<()>{
    if env.call_method(callback,jni_str!("checkLive"),jni_sig!("()Z"),&[])
        .and_then(|v|v.z()).map_err(|_|closed())?{Ok(())}else{Err(closed())}
}
#[expect(unsafe_code,reason="Exact synchronized Java takeFd transfers sole ownership of a valid detached ParcelFileDescriptor into native once")]
fn take_owned_socket(env:&mut Env<'_>,callback:&JObject<'_>)->Result<UnixStream,String>{
    let raw=env.call_method(callback,jni_str!("takeFd"),jni_sig!("()I"),&[])
        .and_then(|v|v.i()).map_err(|_|"Original installed descriptor unavailable")?;
    if raw<0{return Err("Original installed descriptor unavailable".into());}
    // Safety: this callback object is constructed only by the in-process
    // typed FGS owner; takeFd atomically detaches its own service PFD once.
    // No externally supplied integer is accepted. Rust owns and closes it
    // immediately on every success or error path; Java never closes it again.
    let owned=unsafe{OwnedFd::from_raw_fd(raw)};
    Ok(UnixStream::from(owned))
}
pub(super) struct TypedResourceFd<'env,'local>{
    env:&'env mut Env<'local>,
    callback:&'env JObject<'local>,
    original:&'env super::MobileRequest,
    fd:Option<RetainedLocalFd>,
    _slot:Slot,
}
impl<'env,'local> TypedResourceFd<'env,'local>{
    /// Called only after exact Kotlin Binder principal/FGS owner validation
    /// and capturing the actual native mobile epoch from package_policy::owner.
    pub(super) fn capture(env:&'env mut Env<'local>,callback:&'env JObject<'local>,
        original:&'env super::MobileRequest,token:String)->Result<Self,String>{
        if !valid_token(&token)||callback.is_null()||!original.resource_epoch_is_live(){
            return Err("Original installed resource owner retired".into());
        }
        current(env,callback).map_err(|_|"Original installed resource owner retired")?;
        let socket=take_owned_socket(env,callback)?;
        let fd={
            let _entered=original.runtime.enter();
            RetainedLocalFd::new(socket).map_err(|e|e.to_string())?
        };
        let retirement=fd.retirement();
        let slot=Slot::register(token,retirement.clone())?;
        original.resource_epoch_live.as_ref().ok_or("Original installed mobile resource owner retired")?
            .register_fd(&retirement)?;
        let mut result=Self{env,callback,original,fd:Some(fd),_slot:slot};
        // Covers cancellation between Kotlin detached handoff and native
        // registry insertion; either the original lease is still current,
        // or this exact owned fd is dropped, never reopened.
        result.check_live().map_err(|_|"Original installed resource owner retired")?;
        Ok(result)
    }
    fn fd(&self)->io::Result<&RetainedLocalFd>{self.fd.as_ref().ok_or_else(closed)}
    fn fd_mut(&mut self)->io::Result<&mut RetainedLocalFd>{self.fd.as_mut().ok_or_else(closed)}
    pub(super) fn activate_retained(&mut self,role:RetainedResourceRole)->io::Result<()>{
        self.check_live()?;
        if !self.env.call_method(self.callback,jni_str!("beginRetained"),jni_sig!("()Z"),&[])
            .and_then(|v|v.z()).map_err(|_|closed())?{return Err(closed());}
        self.fd_mut()?.begin_retained(role)?;
        self.check_live()
    }
    pub(super) fn require_retained(&mut self)->io::Result<()>{
        if !self.fd()?.is_retained(){return Err(closed());}self.check_live()
    }
    pub(super) fn set_frame_deadline(&mut self,deadline:Option<Instant>)->io::Result<()>{
        self.check_live()?;self.fd_mut()?.set_frame_deadline(deadline)
    }
    pub(super) fn retirement_signal(&self)->io::Result<impl std::future::Future<Output=io::Result<()>>+'_>{
        if !self.original.resource_epoch_is_live(){return Err(closed());}
        self.fd()?.retirement_signal()
    }
}
impl PasswordsTransport for TypedResourceFd<'_,'_>{
    fn check_live(&mut self)->io::Result<()>{
        if !self.original.resource_epoch_is_live(){return Err(closed());}
        self.fd()?.check_live()?;
        current(self.env,self.callback)?;
        if !self.original.resource_epoch_is_live(){return Err(closed());}
        self.fd()?.check_live()
    }
}
impl Read for TypedResourceFd<'_,'_>{
    fn read(&mut self,b:&mut[u8])->io::Result<usize>{self.fd_mut()?.read(b)}
}
impl Write for TypedResourceFd<'_,'_>{
    fn write(&mut self,b:&[u8])->io::Result<usize>{self.fd_mut()?.write(b)}
    fn flush(&mut self)->io::Result<()>{self.fd_mut()?.flush()}
}

#[cfg(feature="android-native-specialized")]
impl centeral::service::LocalFolderTransport for TypedResourceFd<'_,'_>{
    fn begin_retained(&mut self)->io::Result<()>{self.require_retained()}
    fn set_frame_deadline(&mut self,deadline:Option<Instant>)->io::Result<()>{TypedResourceFd::set_frame_deadline(self,deadline)}
    fn retirement_signal(&self)->io::Result<impl std::future::Future<Output=io::Result<()>>+'_>{TypedResourceFd::retirement_signal(self)}
}
#[cfg(feature="android-native-specialized")]
impl centeral::service::ControlRetainedTransport for TypedResourceFd<'_,'_>{
    fn start_control_frame(&mut self)->io::Result<()>{self.set_frame_deadline(Some(Instant::now()+std::time::Duration::from_secs(40)))}
    fn finish_control_frame(&mut self)->io::Result<()>{self.set_frame_deadline(None)}
    fn control_retirement_signal(&self)->io::Result<impl std::future::Future<Output=io::Result<()>>+'_>{TypedResourceFd::retirement_signal(self)}
}
#[cfg(feature="android-native-specialized")]
impl centeral::service::MobileSpecializedTransport for TypedResourceFd<'_,'_>{
    fn configure_mobile_role(&mut self,mode:u8)->io::Result<()>{
        use centeral_sdk::resource_exchange::{CONTROL_PORTABLE,FOLDER_HOST,FOLDER_REQUEST,REVIEWED_FOLDER,MAIL_OWNER};
        match mode{
            FOLDER_REQUEST|MAIL_OWNER=>self.check_live(),
            FOLDER_HOST=>self.activate_retained(RetainedResourceRole::FolderHost),
            REVIEWED_FOLDER=>self.activate_retained(RetainedResourceRole::ReviewedBrowse),
            CONTROL_PORTABLE=>self.activate_retained(RetainedResourceRole::ControlPortable),
            _=>Err(closed()),
        }
    }
}
#[cfg(feature="android-native-specialized")]
impl centeral::service::MobileKeyboardTransport for TypedResourceFd<'_,'_>{
    fn keyboard_retirement(&self)->io::Result<impl std::future::Future<Output=io::Result<()>>+'_>{
        self.retirement_signal()
    }
    fn adopt_keyboard_payload(&mut self)->io::Result<centeral::service::RetainedLocalFdDuplex>{
        self.check_live()?;
        // Original Slot and native epoch weak shutdown stay owned by this
        // JNI dialogue until the exact actor's joined transport settlement.
        self.fd.take().ok_or_else(closed)?.into_keyboard_duplex()
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[tokio::test]
    async fn exact_original_token_retirement_no_other_socket(){
        let(_a,original)=UnixStream::pair().unwrap();
        let(_b,successor)=UnixStream::pair().unwrap();
        let original=RetainedLocalFd::new(original).unwrap();let successor=RetainedLocalFd::new(successor).unwrap();
        let a="a".repeat(32);let b="b".repeat(32);
        let original_slot=Slot::register(a.clone(),original.retirement()).unwrap();
        let successor_slot=Slot::register(b.clone(),successor.retirement()).unwrap();
        assert!(Slot::register(a.clone(),successor.retirement()).is_err());
        retire_token(&a);assert!(original.check_live().is_err());assert!(successor.check_live().is_ok());
        drop(original_slot);retire_token(&a);assert!(successor.check_live().is_ok());
        drop(successor_slot);
    }
}
