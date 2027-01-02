//! Private ordinary own-data admission foundation. No exported raw Request
//! or arbitrary namespace comes from the caller. Platform FD lifecycle must
//! retain the actual Binder installation and Provider owner before invoking.
use super::passwords_bridge::PasswordsTransport;
use super::*;
#[cfg(feature = "gallery-owner-review")]
use crate::service::gallery_owner;
use centeral_sdk::conditional_kv::{KvMutation, KvMutationOutcome, KvMutationTarget};
use centeral_sdk::protocol::{
    ACCOUNT_ONLY_RESOURCE_ID_PREFIX, ACCOUNT_ONLY_RESOURCE_SCOPE_KEY,
    ACCOUNT_ONLY_RESOURCE_SCOPE_V1, ResourceRegistration,
};
use std::io::{Read, Write};
use centeral_sdk::resource_exchange::{self, OwnDataOperation};

const NAMESPACE_PREFIX: &str = "owned-app-v1:";
const OWNER_MARKER: &str = "centeral.owner_binding_v1";
const WIKIDICT_NAMESPACE: &str = "app.smallthingz.dict";
const WIKIDICT_RESOURCE: &str = "account-only-v1:learning-v1";
const WIKIDICT_SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
const MYDL_PACKAGE: &str = "app.itsmesamey.mydl";
const MYDL_RESOURCE: &str = "account-only-v1:mydl-requests-v1";
const MYCAL_PACKAGE: &str = "app.itsmesamey.mycal";
const MYCAL_SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
const MYCAL_RESOURCE: &str = "account-only-v1:mycal-v1";
const MYCAL_LABEL: &str = "MyCal";
const CONTROL_NAMESPACE:&str="app.smallthingz.control";
const CONTROL_RESOURCE:&str="account-only-v1:control.browser-sync.v1";
#[cfg(any(all(target_os="linux",feature="desktop-native-control"),feature="android-native-specialized"))]
#[path="local_integration_control.rs"]
mod control;
#[cfg(any(all(target_os="linux",feature="desktop-native-mail"),feature="android-native-specialized"))]
#[path="local_integration_mail.rs"]
mod mail;
const MAIL_PACKAGE: &str = "app.itsmesamey.mymail";
const MAIL_NAMESPACE:&str="app.smallthingz.bettermail";
const MAIL_CREDENTIALS:&str="account-only-v1:bettermail-credentials";
const MAIL_SETTINGS:&str="account-only-v1:bettermail-settings";
fn mail_app()->AppRecord{
    AppRecord{id:MAIL_NAMESPACE.into(),display_name:"BetterMail".into(),protocols:vec!["bettermail.auth.v1".into(),"bettermail.sync.v1".into()]}
}
fn mail_registration_current(service:&CenteralService,state:&ServiceState)->Result<(),&'static str>{
    use crate::service::bettermail_registration::LegacyDisposition;
    if matches!(service.bettermail_registration.legacy_disposition(service,state,&mail_app(),2),LegacyDisposition::Deny){
        Err("Original MyMail registration review unavailable")
    }else{Ok(())}
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum HistoricalOwned {
    WikiDict, Control, Mail,
    // Only the typed registration below may select the local peer.
    #[cfg(feature = "gallery-owner-review")]
    Gallery(gallery_owner::Candidate),
}
impl HistoricalOwned{
    fn label(self,id:&str)->Option<&'static str>{
        match (self,id){
            #[cfg(feature = "gallery-owner-review")]
            (Self::Gallery(candidate), id) if id == candidate.resource => Some(candidate.label),
            (Self::WikiDict,WIKIDICT_RESOURCE)=>Some("Learning"),
            (Self::Control,CONTROL_RESOURCE)=>Some("Control settings and scripts"),
            (Self::Mail,MAIL_CREDENTIALS)=>Some("BetterMail credentials"),
            (Self::Mail,MAIL_SETTINGS)=>Some("BetterMail settings"),
            _=>None,
        }
    }
}


// This digest is a namespace identity, not a secret/encryption layer. The
// account already owns the resource and the ordinary peer channel replicates
// the ciphertext unchanged. UID/install-time remain per-device lease fences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OwnDataDescriptor {
    package: String,
    historical_package: bool,
    namespace: String,
    binding: String,
    historical: Option<HistoricalOwned>,
}

pub(in crate::service) fn reserved_namespace(app: &str) -> bool {
    #[cfg(feature = "gallery-owner-review")]
    if app == gallery_owner::NAMESPACE {
        return true;
    }
    app.starts_with(NAMESPACE_PREFIX) || ((cfg!(all(target_os="linux", feature="desktop-owned-data")) || cfg!(all(target_os="android", feature="android-owned-data"))) && app == WIKIDICT_NAMESPACE)
        || (cfg!(any(all(target_os="linux",feature="desktop-native-control"),feature="android-native-specialized"))&&app==CONTROL_NAMESPACE)
        || (cfg!(any(all(target_os="linux",feature="desktop-native-mail"),feature="android-native-specialized"))&&app==MAIL_NAMESPACE)
}

fn ordinary_package(package: &str) -> bool {
    let mut count = 0;
    for segment in package.split('.') {
        count += 1;
        let mut bytes = segment.bytes();
        if !bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return false;
        }
    }
    count >= 2
        && !(cfg!(feature="android-native-specialized")&&matches!(package, MAIL_NAMESPACE | MAIL_PACKAGE))
        && !matches!(
            package,
            "dev.mypass"
                | "org.smallthingz.mypass"
                | "app.itsmesamey.mypass"
                | "app.itsmesamey.mykb"
                | "app.itsmesamey.mysync"
                | "app.itsmesamey.mysync.qa"
                | "app.itsmesamey.mysync.ownedwakeqa"
                | "dev.mykb"
                | "app.smallthingz.control"
                | "com.smallthingz.centeral"
                | "com.smallthingz.centeral.qa"
                | "com.smallthingz.centeral.ownedwakeqa"
                | "dev.itsmesamey.mysync"
        )
        && !super::super::personal_apps::is_transport(package)
}
// Exact namespace derivation remains shared with the original platform
// descriptor. Classification of an event is not authorization to read data.
fn ordinary_package_namespace_digest(name: &str) -> [u8;32] {
    let package = name.as_bytes();
    let mut namespace_hash = Sha256::new();
    namespace_hash.update(b"MySync account-owned application namespace v1\0");
    namespace_hash.update((package.len() as u32).to_be_bytes());
    namespace_hash.update(package);
    namespace_hash.finalize().into()
}

/// Only a currently stored, exact ordinary hashed account-owned KV resource
/// needs its own application's generic hint. Other apps cannot use the
/// reserved namespace and reviewed local event access already excludes foreign
/// resources. Native resource-wake capture/publish uses the separate current
/// resource owner, not this durable generic queue. Historical, generic, shared,
/// malformed or uncertain rows keep the existing event fanout.
pub(in crate::service) fn ordinary_resource_event_owner_only(
    state: &ServiceState, resource: &ResourceRecord,
) -> bool {
    if !resource.key.app_id.starts_with(NAMESPACE_PREFIX)
        || resource.kind != ResourceKind::KeyValue
        || !hex(&state.local_public_key,64) || !hex(&resource.public_key,64)
        || !account_only_resource(resource) || !scoped_local_owner(state, resource)
        || resource.metadata.len() != 2
        || resource.metadata.get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY).map(String::as_str) != Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1)
        || !resource.metadata.get(OWNER_MARKER).is_some_and(|binding| hex(binding,64))
        || state.pending_resource_deletions.iter().any(|key| key == &resource.key)
        || state.groups.iter().any(|group| group.resources.contains(&resource.key))
    { return false; }
    let mut apps = state.apps.iter().filter(|app| app.id == resource.key.app_id);
    let Some(app) = apps.next() else { return false; };
    if apps.next().is_some() || !app.protocols.is_empty() || !ordinary_package(&app.display_name)
        || (app.display_name==MYDL_PACKAGE && (resource.key.resource_id!=MYDL_RESOURCE||resource.display_name!="MyDL"))
        || (app.display_name==MYCAL_PACKAGE && (resource.key.resource_id!=MYCAL_RESOURCE||resource.display_name!=MYCAL_LABEL))
    { return false; }
    let mut namespace=[0;64];
    if hex::encode_to_slice(ordinary_package_namespace_digest(&app.display_name),&mut namespace).is_err()
        || app.id.strip_prefix(NAMESPACE_PREFIX).map(str::as_bytes)!=Some(namespace.as_slice())
    { return false; }
    let mut matching=state.resources.iter().filter(|current|current.key==resource.key);
    matching.next()==Some(resource) && matching.next().is_none()
}

impl OwnDataDescriptor {
    /// Called only with the actual already verified local package principal.
    /// Stable across equal signing set on linked devices, never a string
    /// supplied in the wire request. An APK update gets a fresh local lease.
    pub(super) fn from_principal(principal: &LocalPackagePrincipal) -> Result<Self, &'static str> {
        if !principal.valid() || !ordinary_package(&principal.package_name) {
            return Err("Ordinary own-data principal unavailable");
        }
        if principal.package_name == WIKIDICT_NAMESPACE {
            if principal.signer_sha256.len() != 1 || principal.signer_sha256[0] != WIKIDICT_SIGNER {
                return Err("Original application signing identity changed");
            }
            return Ok(Self::wikidict());
        }
        #[cfg(feature = "gallery-owner-review")]
        if let Some(owner) = gallery_owner::android(&principal.package_name, &principal.signer_sha256)? {
            return Ok(Self::gallery(owner));
        }
        if matches!(principal.package_name.as_str(), MYCAL_PACKAGE | MYDL_PACKAGE)
            && principal.signer_sha256.as_slice() != [MYCAL_SIGNER]
        {
            return Err("Original application signing identity changed");
        }
        Ok(Self::package_descriptor(&principal.package_name, &principal.signer_sha256))
    }

    // Retain the ordinary Android namespace and owner marker. Only the
    // verified package or its exact OS-installed desktop counterpart may
    // reach this binding. Neither identity is supplied over the wire.
    fn package_descriptor(name: &str, signers: &[String]) -> Self {
        let package = name.as_bytes();
        let namespace = format!("{NAMESPACE_PREFIX}{}",hex::encode(ordinary_package_namespace_digest(name)));
        let mut hasher = Sha256::new();
        hasher.update(b"MySync verified application signing binding v1\0");
        hasher.update((package.len() as u32).to_be_bytes());
        hasher.update(package);
        hasher.update((signers.len() as u32).to_be_bytes());
        for signer in signers {
            hasher.update(signer.as_bytes());
        }
        let binding = hex::encode(hasher.finalize());
        Self {
            package: name.to_owned(),
            historical_package: true,
            namespace,
            binding,
            historical: None,
        }
    }

    #[cfg(all(target_os="linux",feature="desktop-owned-data"))]
    fn desktop(identity:&super::super::desktop_own_data_identity::DesktopOwnIdentity)->Self{
        #[cfg(feature = "gallery-owner-review")]
        if let Some(owner) = identity.gallery {
            return Self::gallery(owner);
        }
        if identity.known_mydl {
            return Self::package_descriptor(MYDL_PACKAGE, &[MYCAL_SIGNER.to_owned()]);
        }
        if identity.known_mycal {
            return Self::package_descriptor(MYCAL_PACKAGE, &[MYCAL_SIGNER.to_owned()]);
        }
        if identity.known_wikidict {
            return Self::wikidict();
        }
        Self{package:identity.label.clone(),historical_package:false,namespace:identity.namespace.clone(),binding:identity.binding.clone(),historical:None}
    }

    // The exact previously published package/signer and privileged installed
    // executable both designate this historical namespace. Existing data
    // and metadata stay byte-for-byte unchanged; no inferred alias.
    fn wikidict() -> Self {
        Self {
            package: "WikiDict".into(),
            historical_package: false,
            namespace: WIKIDICT_NAMESPACE.into(),
            binding: String::new(),
            historical: Some(HistoricalOwned::WikiDict),
        }
    }
    #[cfg(any(all(target_os="linux",feature="desktop-native-control"),feature="android-native-specialized"))]
    fn control()->Self{
        Self{package:"Control".into(),historical_package:false,namespace:CONTROL_NAMESPACE.into(),binding:String::new(),historical:Some(HistoricalOwned::Control)}
    }
    fn known_control(&self)->bool{self.historical==Some(HistoricalOwned::Control)}
    #[cfg(any(all(target_os="linux",feature="desktop-native-mail"),feature="android-native-specialized"))]
    fn mail()->Self{
        Self{package:"BetterMail".into(),historical_package:false,namespace:MAIL_NAMESPACE.into(),binding:String::new(),historical:Some(HistoricalOwned::Mail)}
    }
    fn known_mail(&self)->bool{self.historical==Some(HistoricalOwned::Mail)}
    #[cfg(feature = "gallery-owner-review")]
    fn gallery(owner: gallery_owner::Candidate) -> Self {
        Self {
            package: owner.label.into(),
            historical_package: false,
            namespace: owner.namespace.into(),
            binding: String::new(),
            historical: Some(HistoricalOwned::Gallery(owner)),
        }
    }
    fn is_gallery(&self) -> bool {
        #[cfg(feature = "gallery-owner-review")]
        if let Some(HistoricalOwned::Gallery(_)) = self.historical {
            return true;
        }
        false
    }
    fn is_mycal(&self) -> bool {
        self.historical_package && self.package == MYCAL_PACKAGE
    }
    fn permits_resource(&self, id: &str) -> bool {
        if self.package == MYDL_PACKAGE {
            return self.historical_package && id == MYDL_RESOURCE;
        }
        if self.is_mycal() {
            return id == MYCAL_RESOURCE;
        }
        self.historical.is_none_or(|owner|owner.label(id).is_some())
    }
    fn registration_allowed(&self, reg: &ResourceRegistration) -> bool {
        reg.kind == ResourceKind::KeyValue && self.permits_resource(&reg.id)
            && (self.package != MYDL_PACKAGE || reg.display_name == "MyDL")
            && (!self.is_mycal() || reg.display_name == MYCAL_LABEL)
            && if let Some(owner)=self.historical {
                owner.label(&reg.id)==Some(reg.display_name.as_str()) && reg.metadata.len() == 1
                    && reg.metadata.get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY).map(String::as_str) == Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1)
            } else {
                reg.metadata.get(OWNER_MARKER) == Some(&self.binding) && reg.metadata.len() == 2
            }
    }
    pub(super) fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Old unbound package namespace cannot silently become this identity's
    /// property or be reset under a replacement package signer. A known
    /// legacy app needs a separate original durable binding receipt first.
    pub(super) fn check_current(
        &self,
        state: &ServiceState,
        account: &str,
    ) -> Result<(), &'static str> {
        if !hex(account, 64) || state.local_public_key != account {
            return Err("Own-data account changed");
        }
        if self.historical_package && (state.apps.iter().any(|app| app.id == self.package)
            || state
                .resources
                .iter()
                .any(|resource| resource.key.app_id == self.package)
            || state
                .pending_resource_deletions
                .iter()
                .any(|resource| resource.app_id == self.package)
        ) {
            return Err("Historical namespace binding unavailable");
        }
        let mut apps = state.apps.iter().filter(|app| app.id == self.namespace);
        let registered = apps.next();
        if registered.is_some_and(|app| {
            if self.known_mail(){
                app.display_name!="BetterMail"||!(app.protocols==["bettermail.auth.v1","bettermail.sync.v1"]
                    ||app.protocols==["bettermail.auth.v1","bettermail.sync.v1","centeral.enrollment-control.v1","centeral.owned-record.v1"])
            }else{!app.protocols.is_empty()||app.display_name!=self.package}
        })
            || apps.next().is_some()
        {
            return Err("Own-data namespace conflict");
        }
        let mut resources = state
            .resources
            .iter()
            .filter(|resource| resource.key.app_id == self.namespace)
            .peekable();
        // A bare registration contains no verified signer binding. The new
        // actor commits first resource marker and app row atomically; never
        // adopt a historic unbound app registration or signer replacement.
        if (self.historical.is_none() && registered.is_some() != resources.peek().is_some())
            || (self.historical.is_some() && registered.is_none() && resources.peek().is_some()) {
            return Err("Historical namespace binding unavailable");
        }
        if resources.any(|resource| !self.owns_resource(state, resource))
            || state
                .pending_resource_deletions
                .iter()
                .any(|resource| resource.app_id == self.namespace)
        {
            return Err("Own-data namespace conflict");
        }
        Ok(())
    }

    pub(super) fn owns_resource(&self, state: &ServiceState, resource: &ResourceRecord) -> bool {
        resource.key.app_id == self.namespace
            && resource.kind == ResourceKind::KeyValue
            && account_only_resource(resource)
            && scoped_local_owner(state, resource)
            && self.permits_resource(&resource.key.resource_id)
            && (self.package != MYDL_PACKAGE || resource.display_name == "MyDL")
            && (!self.is_mycal() || resource.display_name == MYCAL_LABEL)
            && if let Some(owner)=self.historical {
                owner.label(&resource.key.resource_id)==Some(resource.display_name.as_str()) && resource.metadata.len() == 1
                    && resource.metadata.get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY).map(String::as_str) == Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1)
            } else {
                resource.metadata.get(OWNER_MARKER) == Some(&self.binding) && resource.metadata.len() == 2
            }
    }

    fn registration(&self, id: String, label: String) -> ResourceRegistration {
        let mut metadata = BTreeMap::from([(
            ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
            ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
        )]);
        if self.historical.is_none() {
            metadata.insert(OWNER_MARKER.into(), self.binding.clone());
        }
        ResourceRegistration {
            id,
            display_name: label,
            kind: ResourceKind::KeyValue,
            metadata,
        }
    }

    /// Typed internal translation only. Never feed arbitrary raw Request or
    /// app id from an Android client into the generic desktop provider.
    #[cfg(test)]
    pub(super) fn request(&self, op: OwnDataOperation) -> Request {
        match op {
            OwnDataOperation::Describe { .. } => panic!("Owner evidence has no generic IPC request"),
            OwnDataOperation::Roster => Request::ListAppDataDevices,
            OwnDataOperation::Register { id, label } => {
                Request::RegisterResource(self.registration(id, label))
            }
            OwnDataOperation::Get { id, key } => Request::KvGet {
                resource_id: id,
                key,
            },
            OwnDataOperation::Put { id, key, value } => Request::KvPut {
                resource_id: id,
                key,
                value,
            },
            OwnDataOperation::Delete { id, key } => Request::KvDelete {
                resource_id: id,
                key,
            },
            OwnDataOperation::Seal { id, value } => Request::SealAppData {
                resource_id: id,
                value,
            },
            OwnDataOperation::Open { id, value } => Request::OpenAppData {
                resource_id: id,
                value,
            },
        }
    }
}

fn active_roster<'a>(state:&'a ServiceState,local:&str)->Result<BTreeSet<&'a str>,&'static str>{
    let mut seen=BTreeSet::new();
    let mut active=BTreeSet::new();
    for row in &state.devices{
        if !hex(&row.id,64)||!seen.insert(row.id.as_str()){return Err("Own-data roster invalid");}
        if !row.revoked{
            active.insert(row.id.as_str());
            if active.len()>128{return Err("Own-data roster limit");}
        }
    }
    if !active.contains(local){return Err("Own-data roster changed");}
    Ok(active)
}
#[cfg(any(all(target_os="linux",feature="desktop-native-control"),feature="android-native-specialized"))]
pub trait ControlRetainedTransport:PasswordsTransport{
    fn start_control_frame(&mut self)->std::io::Result<()>;
    fn finish_control_frame(&mut self)->std::io::Result<()>;
    fn control_retirement_signal(&self)->std::io::Result<impl std::future::Future<Output=std::io::Result<()>>+'_>;
}

/// Exact process-local lease; neither its descriptor nor a retirement handle
/// is minted from a generic Provider request. State → lease lock order.
pub(in crate::service) struct OwnDataOwner {
    descriptor: OwnDataDescriptor,
    account: String,
    local: String,
    core_generation: Arc<str>,
    mobile_epoch: Option<String>,
    expected_active:Option<BTreeSet<String>>,
    open: AtomicBool,
    gate: StdMutex<()>,
}
impl OwnDataOwner {
    pub(in crate::service) fn permits(&self, app: &str, request: &Request) -> bool {
        app == self.descriptor.namespace()
            && matches!(request,Request::RegisterResource(reg)
            if self.descriptor.registration_allowed(reg))
    }
    pub(in crate::service) fn app_record(&self) -> AppRecord {
        if self.descriptor.known_mail(){return mail_app();}
        AppRecord {
            id: self.descriptor.namespace().into(),
            display_name: self.descriptor.package.clone(),
            protocols: vec![],
        }
    }
    fn current(&self, service: &CenteralService, state: &ServiceState) -> Result<(), &'static str> {
        if service.local_integrations.closed.load(Ordering::Acquire) || !Arc::ptr_eq(&self.core_generation,&service.provider_write_generation) {
            return Err("Original Provider is closed");
        }
        self.descriptor.check_current(state, &self.account)?;
        if self.descriptor.known_mail(){mail_registration_current(service,state)?;}
        let mut current = state
            .devices
            .iter()
            .filter(|row| row.current && !row.revoked);
        if state.current_device_id != self.local
            || current.next().map(|row| row.id.as_str()) != Some(self.local.as_str())
            || current.next().is_some()
        {
            return Err("Own-data local device changed");
        }
        if let Some(expected)=&self.expected_active{
            if !active_roster(state,&self.local)?.iter().copied().eq(expected.iter().map(String::as_str)){
                return Err("Original application active roster changed");
            }
        }
        Ok(())
    }
}
pub(in crate::service) fn check(
    service: &CenteralService,
    state: &ServiceState,
    app: &str,
) -> Result<(), &'static str> {
    let _guard = admit(service, state, app)?;
    Ok(())
}
pub(in crate::service) fn admit<'a>(
    service: &'a CenteralService,
    state: &ServiceState,
    app: &str,
) -> Result<Option<std::sync::MutexGuard<'a, ()>>, &'static str> {
    let Some(owner) = service.local_own_data_owner.as_ref() else {
        return if reserved_namespace(app) {
            Err("Original application data owner unavailable")
        } else {
            Ok(None)
        };
    };
    if owner.descriptor.namespace() != app {
        return Err("Original application data owner changed");
    }
    let guard = owner
        .gate
        .lock()
        .map_err(|_| "Original application data owner unavailable")?;
    if !owner.open.load(Ordering::Acquire) {
        return Err("Original application data owner retired");
    }
    owner.current(service, state)?;
    Ok(Some(guard))
}

/// Held only by the actual platform FD worker; retirement never searches
/// for or adopts a replacement lease.
#[derive(Clone)]
pub struct OwnDataRetirement(Arc<OwnDataOwner>);
impl OwnDataRetirement {
    pub fn retire(&self) {
        // Linearize closure without blocking the Android owner callback.
        // A queue commitment already holding admission remains its original
        // operation and can report unknown; no later admission can enter.
        self.0.open.store(false, Ordering::Release);
    }
}

pub struct OwnDataExchange {
    service: CenteralService,
    owner: Arc<OwnDataOwner>,
    local: String,
}
impl Drop for OwnDataExchange {
    fn drop(&mut self) {
        self.retirement().retire();
    }
}
impl LocalIntegrationController {
    /// Trusted same-process OS adapter only: actual installation identity
    /// still checked by that adapter for this complete retained FD.
    pub async fn open_own_data_exchange(
        &self,
        account: String,
        principal: LocalPackagePrincipal,
        mobile_epoch: String,
    ) -> Result<OwnDataExchange, String> {
        let service = self
            .service(false)
            .map_err(|_| "Original Provider unavailable")?
            .clone();
        let descriptor=OwnDataDescriptor::from_principal(&principal)?;
        open_descriptor(service,account,descriptor,Some(mobile_epoch)).await
    }
    /// In-process trusted platform registration only. Binder install/UID
    /// epoch must be verified by the retained FGS before capture and take.
    /// This cannot choose an app id or a foreign resource.
    pub async fn subscribe_own_resource_wake(
        &self, account: String, principal: LocalPackagePrincipal, id: String,
    ) -> Result<OwnResourceWake, String> {
        let service = self.service(false).map_err(|_| "Original Provider unavailable")?;
        let descriptor = OwnDataDescriptor::from_principal(&principal)?;
        let state = service.state.lock().await;
        descriptor.check_current(&state, &account)?;
        let resource = CenteralService::owned_resource_locked(&state, descriptor.namespace(), &id, &[ResourceKind::KeyValue])
            .map_err(|_| "Original own-data resource unavailable")?;
        if !descriptor.owns_resource(&state, &resource) { return Err("Original own-data resource changed".into()); }
        let subscription = service.local_integrations.resource_wake.subscribe(&state, resource, false)?;
        Ok(OwnResourceWake { subscription, principal, descriptor, account, provider: service.provider_write_generation.clone() })
    }
    pub async fn take_own_resource_wake(
        &self, wake: &OwnResourceWake, principal: &LocalPackagePrincipal,
    ) -> Result<bool, String> {
        let service = self.service(false).map_err(|_| "Original Provider unavailable")?;
        if &wake.principal != principal || service.provider_write_generation != wake.provider {
            return Err("Original resource wake owner changed".into());
        }
        let state = service.state.lock().await;
        wake.descriptor.check_current(&state, &wake.account)?;
        Ok(wake.subscription.take_current(&state))
    }
}
pub struct OwnResourceWake {
    subscription: resource_wake::ResourceWakeSubscription,
    principal: LocalPackagePrincipal,
    descriptor: OwnDataDescriptor,
    account: String,
    provider: Arc<str>,
}
async fn open(
    service: CenteralService,
    account: String,
    principal: LocalPackagePrincipal,
) -> Result<OwnDataExchange, String> {
    let descriptor = OwnDataDescriptor::from_principal(&principal)?;
    open_descriptor(service,account,descriptor,None).await
}
#[cfg(all(target_os="linux",feature="desktop-owned-data"))]
pub(in crate::service) async fn open_desktop(
    service:CenteralService,
    identity:&super::super::desktop_own_data_identity::DesktopOwnIdentity,
)->Result<OwnDataExchange,String>{
    let account=service.state.lock().await.local_public_key.clone();
    open_descriptor(service,account,OwnDataDescriptor::desktop(identity),None).await
}
#[cfg(all(target_os="linux",feature="desktop-native-control"))]
pub(in crate::service) async fn open_control_desktop(service:CenteralService,identity:&super::super::desktop_own_data_identity::DesktopOwnIdentity)->Result<OwnDataExchange,String>{
    if !identity.known_control{return Err("Original Control executable unavailable".into());}
    let account=service.state.lock().await.local_public_key.clone();
    open_descriptor(service,account,OwnDataDescriptor::control(),None).await
}
#[cfg(feature="android-native-specialized")]
pub(super) async fn open_control_android(service:CenteralService,principal:&LocalPackagePrincipal,account:String,mobile_epoch:String)->Result<OwnDataExchange,String>{
    if !principal.valid()||principal.package_name!=CONTROL_NAMESPACE||principal.signer_sha256.as_slice()!=[WIKIDICT_SIGNER]{
        return Err("Original Control installed application identity changed".into());
    }
    open_descriptor(service,account,OwnDataDescriptor::control(),Some(mobile_epoch)).await
}
#[cfg(all(target_os="linux",feature="desktop-native-mail"))]
pub(in crate::service) async fn open_mail_desktop(service:CenteralService,identity:&super::super::desktop_own_data_identity::DesktopOwnIdentity)->Result<OwnDataExchange,String>{
    if !identity.known_mymail{return Err("Original MyMail executable unavailable".into());}
    let account=service.state.lock().await.local_public_key.clone();
    open_descriptor(service,account,OwnDataDescriptor::mail(),None).await
}
#[cfg(feature="android-native-specialized")]
pub(super) async fn open_mail_android(service:CenteralService,principal:&LocalPackagePrincipal,account:String,mobile_epoch:String)->Result<OwnDataExchange,String>{
    // Exact current installed leaf independently verified; no past lineage
    // or caller-supplied namespace grants historical credential access.
    if !principal.valid()||principal.package_name!=MAIL_PACKAGE||principal.signer_sha256.as_slice()!=[WIKIDICT_SIGNER]{
        return Err("Original MyMail installed application identity changed".into());
    }
    open_descriptor(service,account,OwnDataDescriptor::mail(),Some(mobile_epoch)).await
}
async fn open_descriptor(mut service:CenteralService,account:String,descriptor:OwnDataDescriptor,mobile_epoch:Option<String>)->Result<OwnDataExchange,String>{
    if mobile_epoch.as_ref().is_some_and(|epoch| !hex(epoch,64)){return Err("Original mobile Provider owner invalid".into());}
    let (local,expected_active) = {
        let state = service.state.lock().await;
        descriptor.check_current(&state, &account)?;
        if descriptor.known_mail(){mail_registration_current(&service,&state)?;}
        let mut current = state
            .devices
            .iter()
            .filter(|row| row.current && !row.revoked);
        let id = current
            .next()
            .ok_or("Own-data local device unavailable")?
            .id
            .clone();
        if current.next().is_some() || state.current_device_id != id || !hex(&id, 64) {
            return Err("Own-data local device unavailable".into());
        }
        let roster=if descriptor.known_control()||descriptor.known_mail()||descriptor.is_gallery(){Some(active_roster(&state,&id)?.into_iter().map(str::to_owned).collect())}else{None};
        (id,roster)
    };
    let owner = Arc::new(OwnDataOwner {
        descriptor,
        account,
        local: local.clone(),
        core_generation: service.provider_write_generation.clone(),
        mobile_epoch,
        expected_active,
        open: AtomicBool::new(true),
        gate: StdMutex::new(()),
    });
    service.local_own_data_owner = Some(owner.clone());
    Ok(OwnDataExchange {
        service,
        owner,
        local,
    })
}
impl OwnDataExchange {
    #[cfg(feature="android-native-specialized")]
    pub(super) fn original_identity(&self)->(&str,&str){(&self.owner.account,&self.local)}
    pub fn retirement(&self) -> OwnDataRetirement {
        OwnDataRetirement(self.owner.clone())
    }
    async fn verify(&self) -> Result<(), String> {
        let state = self.service.state.lock().await;
        check(&self.service, &state, self.owner.descriptor.namespace())?;
        if state
            .devices
            .iter()
            .filter(|row| row.current && !row.revoked)
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>()
            != [self.local.as_str()]
        {
            return Err("Own-data local device changed".into());
        }
        Ok(())
    }
    #[cfg(any(all(target_os="linux",feature="desktop-native-mail"),feature="android-native-specialized"))]
    async fn mail_register_app_bound(&self,io:&mut impl PasswordsTransport)->Result<OwnDataReply,String>{
        if !self.owner.descriptor.known_mail(){return Err("Original MyMail owner unavailable".into());}
        let guard=Some(self.service.controlled.registration_gate.lock().await);
        let app=mail_app();
        match self.service.register_app_bound(MAIL_NAMESPACE,AppRegistration{display_name:app.display_name,protocols:app.protocols},guard,
            ||io.check_live().is_ok()).await {
            Response::App(_)=>Ok(OwnDataReply::Applied),
            Response::Error{code,..} if code=="storage"=>Ok(OwnDataReply::Unknown),
            _=>Err("Original MyMail registration unavailable".into()),
        }
    }
    async fn target(&self, id: &str) -> Result<KvMutationTarget, String> {
        let state = self.service.state.lock().await;
        let app = self.owner.descriptor.namespace();
        check(&self.service, &state, app)?;
        if !self.owner.descriptor.permits_resource(id) {
            return Err("Own-data resource unavailable".into());
        }
        let registration = self
            .service
            .app_registration_binding(&state, app)
            .map_err(|_| "Own-data registration changed")?
            .ok_or("Own-data registration unavailable")?;
        let resource =
            CenteralService::owned_resource_locked(&state, app, id, &[ResourceKind::KeyValue])
                .map_err(|_| "Own-data resource unavailable")?;
        if !self.owner.descriptor.owns_resource(&state, &resource) {
            return Err("Own-data resource binding changed".into());
        }
        Ok(KvMutationTarget {
            registration,
            resource,
        })
    }

    #[cfg(all(target_os="linux",any(feature="desktop-native-folder",feature="desktop-native-control",feature="desktop-native-mail")))]
    pub(in crate::service) fn desktop_identity(&self)->(&str,&str){(&self.owner.account,&self.local)}
    /// ORE1 common local prelude; mode 0 identity only, mode 2 typed one-op.
    /// No generic remote request, no arbitrary account/namespace, no repeat
    /// after unknown. Values are opaque and bounded before writing.
    pub async fn serve(self, io: &mut impl PasswordsTransport) -> Result<(), String> {
        let closed = |_| "Resource exchange closed";
        self.verify().await?;
        io.check_live().map_err(closed)?;
        let confirmed=if let Some(epoch)=self.owner.mobile_epoch.as_ref(){
            resource_exchange::write_android_identity(io,&self.owner.account,&self.local,epoch)?;
            resource_exchange::read_android_confirmation_mode_checked(io,&[resource_exchange::ORDINARY_OWN_DATA],&self.owner.account,epoch,|original|original.check_live().map_err(closed))?!=resource_exchange::IDENTITY_ONLY
        }else{
            resource_exchange::write_identity(io,&self.owner.account,&self.local)?;
            resource_exchange::read_confirmation_checked(io,resource_exchange::ORDINARY_OWN_DATA,&self.owner.account,|original|original.check_live().map_err(closed))?
        };
        io.check_live().map_err(closed)?;
        if !confirmed{return Ok(());}
        self.serve_confirmed(io).await
    }
    pub(in crate::service) async fn serve_confirmed(self,io:&mut impl PasswordsTransport)->Result<(),String>{
        if self.owner.descriptor.known_control()||self.owner.descriptor.known_mail(){return Err("Original application requires its typed exchange".into());}
        let closed=|_|"Resource exchange closed";
        let op=resource_exchange::read_operation(io)?;
        self.verify().await?;
        io.check_live().map_err(closed)?;
        let response = self.execute(op, io).await;
        io.check_live().map_err(closed)?;
        self.verify().await?;
        let reply=match response{
            Ok(OwnDataReply::Applied)=>resource_exchange::Reply::Applied,
            Ok(OwnDataReply::Absent)=>resource_exchange::Reply::Absent,
            Ok(OwnDataReply::Value(value))=>resource_exchange::Reply::Value(value),
            Ok(OwnDataReply::Unknown)=>return Err("Own-data receipt unknown".into()),
            Err(_)=>resource_exchange::Reply::Rejected,
        };
        resource_exchange::write_reply(io,&reply)?;
        Ok(())
    }
    // ODR1 is a read-only snapshot of the admitted owner. No app-supplied
    // value or registration can turn an ordinary caller into a family.
    fn describe(&self, state: &ServiceState, id: &str) -> Result<OwnDataReply, &'static str> {
        let owner = &self.owner.descriptor;
        if !owner.is_mycal() || id != MYCAL_RESOURCE {
            return Err("Verified owner family unavailable");
        }
        let short = id
            .strip_prefix(ACCOUNT_ONLY_RESOURCE_ID_PREFIX)
            .ok_or("Invalid scope")?;
        let registration = self
            .service
            .app_registration_binding(state, owner.namespace())
            .map_err(|_| "Own-data registration changed")?;
        let mut records = state
            .resources
            .iter()
            .filter(|r| r.key.app_id == owner.namespace());
        let mut value = Vec::with_capacity(192);
        value.extend_from_slice(b"ODR1");
        value.push(1); // account-only
        value.extend_from_slice(&1u32.to_be_bytes()); // verified family
        for field in [owner.package.as_str(), owner.namespace()] {
            value.extend_from_slice(&(field.len() as u16).to_be_bytes());
            value.extend_from_slice(field.as_bytes());
        }
        let mut digest = [0; 32];
        hex::decode_to_slice(&owner.binding, &mut digest).map_err(|_| "Invalid owner binding")?;
        value.push(1);
        value.extend_from_slice(&digest);
        value.push(short.len() as u8);
        value.extend_from_slice(short.as_bytes());
        match (registration, records.next(), records.next()) {
            (None, None, None) => value.push(0),
            (Some(binding), Some(record), None) if owner.owns_resource(state, record) => {
                let revision = binding.registration_revision.as_bytes();
                if !(1..=256).contains(&revision.len()) {
                    return Err("Invalid registration revision");
                }
                hex::decode_to_slice(&record.public_key, &mut digest).map_err(|_| "Invalid resource key")?;
                value.push(1);
                value.extend_from_slice(&digest);
                value.extend_from_slice(&(revision.len() as u16).to_be_bytes());
                value.extend_from_slice(revision);
            }
            _ => return Err("Ambiguous resource registration"),
        }
        Ok(OwnDataReply::Value(value))
    }

    #[cfg(feature = "gallery-owner-review")]
    async fn register_gallery(
        &self, candidate: gallery_owner::Candidate, label: &str, io: &mut impl PasswordsTransport,
    ) -> Result<OwnDataReply, String> {
        use crate::service::gallery_exchange::Binding;
        // The local registration label selects an already linked peer. Only
        // the canonical label is replicated. Neither peer can select the other remotely.
        let peer = label.strip_prefix("MyGallery ").filter(|id| hex(id, 64) && *id != self.local)
            .ok_or("Explicit Gallery peer required")?;
        let phone_local = candidate.role == gallery_owner::Role::Phone;
        let (phone, desktop) = if phone_local { (self.local.as_str(), peer) } else { (peer, self.local.as_str()) };
        let app = candidate.namespace;
        let id = candidate.resource;
        {
            let state = self.service.state.lock().await;
            check(&self.service, &state, app)?;
            if !active_roster(&state, &self.local)?.contains(peer) {
                return Err("Gallery peer unavailable".into());
            }
            if let Some(binding) = &state.gallery_binding {
                if binding.account != self.owner.account || binding.phone != phone || binding.desktop != desktop {
                    return Err("Gallery pair changed".into());
                }
                if !state.resources.iter().any(|r| binding.current(&state, r).is_some()) {
                    return Err("Gallery resource changed".into());
                }
                return Ok(OwnDataReply::Applied);
            }
            if !phone_local && !state.resources.iter().any(|r| r.key.app_id == app && r.key.resource_id == id) {
                return Ok(OwnDataReply::Absent);
            }
        }
        if phone_local {
            let registration = self.owner.descriptor.registration(id.into(), candidate.label.into());
            match self.service.register_resource_bound(app, registration, None, || io.check_live().is_ok()).await {
                Response::Resource(_) => (),
                Response::Error { code, .. } if code == "storage" => return Ok(OwnDataReply::Unknown),
                _ => return Err("Gallery registration refused".into()),
            }
        }
        let target = self.target(id).await?;
        let mut state = self.service.state.lock().await;
        io.check_live().map_err(|_| "Gallery registration cancelled")?;
        let _lease = admit(&self.service, &state, app)?;
        let binding = Binding { account: self.owner.account.clone(), phone: phone.into(), desktop: desktop.into(),
            incarnation: target.resource.public_key.clone() };
        if !state.resources.contains(&target.resource) || binding.current(&state, &target.resource).is_none() {
            return Err("Gallery binding changed".into());
        }
        if let Some(previous) = &state.gallery_binding {
            return if previous == &binding { Ok(OwnDataReply::Applied) } else { Err("Gallery pair changed".into()) };
        }
        state.gallery_binding = Some(binding);
        if self.service.persist(&state).is_err() {
            state.gallery_binding = None;
            return Ok(OwnDataReply::Unknown);
        }
        Ok(OwnDataReply::Applied)
    }
    async fn execute(
        &self,
        op: OwnDataOperation,
        io: &mut impl PasswordsTransport,
    ) -> Result<OwnDataReply, String> {
        #[cfg(feature = "gallery-owner-review")]
        if let Some(HistoricalOwned::Gallery(candidate)) = self.owner.descriptor.historical {
            match &op {
                OwnDataOperation::Roster => (),
                OwnDataOperation::Register { id, label } if id == candidate.resource => {
                    return self.register_gallery(candidate, label, io).await;
                }
                OwnDataOperation::Get { id, .. } | OwnDataOperation::Put { id, .. }
                    if id == candidate.resource => (),
                _ => return Err("Unsupported Gallery operation".into()),
            }
        }
        let app = self.owner.descriptor.namespace();
        match op {
            OwnDataOperation::Describe { id } => {
                let state = self.service.state.lock().await;
                let _admission = admit(&self.service, &state, app)?;
                io.check_live().map_err(|_| "Owner description cancelled")?;
                Ok(self.describe(&state, &id)?)
            }
            OwnDataOperation::Roster => {
                let state = self.service.state.lock().await;
                let _admission = admit(&self.service, &state, app)?;
                io.check_live().map_err(|_| "Own-data roster cancelled")?;
                let active=active_roster(&state,&self.local)?;
                let mut value = Vec::with_capacity(2 + 64 * active.len());
                value.extend_from_slice(&(active.len() as u16).to_be_bytes());
                for id in active {
                    value.extend_from_slice(id.as_bytes());
                }
                Ok(OwnDataReply::Value(value))
            }
            OwnDataOperation::Register { id, label } => {
                let registration = self.owner.descriptor.registration(id, label);
                if !self.owner.descriptor.registration_allowed(&registration) {
                    return Err("Own-data registration refused".into());
                }
                let resource = match self
                    .service
                    .register_resource_bound(
                        app,
                        registration,
                        None,
                        || io.check_live().is_ok(),
                    )
                    .await
                {
                    Response::Resource(resource) => resource,
                    Response::Error { code, .. }
                        if matches!(
                            code.as_str(),
                            "resource_id"
                                | "display_name"
                                | "metadata"
                                | "resource_scope"
                                | "resource_conflict"
                                | "resource_limit"
                                | "app_limit"
                        ) =>
                    {
                        return Err("Own-data registration refused".into());
                    }
                    _ => return Ok(OwnDataReply::Unknown),
                };
                let state = self.service.state.lock().await;
                check(&self.service, &state, app)?;
                if !self.owner.descriptor.owns_resource(&state, &resource) {
                    return Err("Own-data resource binding changed".into());
                }
                Ok(OwnDataReply::Applied)
            }
            OwnDataOperation::Get { id, key } => {
                let target = self.target(&id).await?;
                match self
                    .service
                    .conditional_kv_read_full_owned(app, target, key, || io.check_live().is_ok())
                    .await
                {
                    Response::ValueRange(value) => match value.value {
                        None if value.total_size == 0 && value.content_hash.is_none() => {
                            Ok(OwnDataReply::Absent)
                        }
                        Some(bytes)
                            if bytes.len() as u64 == value.total_size
                                && value.content_hash.as_deref()
                                    == Some(hex::encode(Sha256::digest(&bytes)).as_str()) =>
                        {
                            Ok(OwnDataReply::Value(bytes))
                        }
                        _ => Err("Own-data snapshot invalid".into()),
                    },
                    _ => Err("Own-data snapshot unavailable".into()),
                }
            }
            OwnDataOperation::Put { id, key, value } => {
                self.mutate(&id, KvMutation::Put { key, value }, io).await
            }
            OwnDataOperation::Delete { id, key } => {
                self.mutate(&id, KvMutation::Delete { key }, io).await
            }
            OwnDataOperation::Seal { id, value } => self.crypt(&id, value, true, io).await,
            OwnDataOperation::Open { id, value } => self.crypt(&id, value, false, io).await,
        }
    }
    async fn mutate(
        &self,
        id: &str,
        mutation: KvMutation,
        io: &mut impl PasswordsTransport,
    ) -> Result<OwnDataReply, String> {
        let target = self.target(id).await?;
        match self
            .service
            .conditional_kv_mutation_owned(
                self.owner.descriptor.namespace(),
                target,
                mutation,
                || io.check_live().is_ok(),
            )
            .await
        {
            Response::KvMutation(KvMutationOutcome::Applied { .. }) => Ok(OwnDataReply::Applied),
            Response::KvMutation(KvMutationOutcome::Rejected { .. }) => {
                Err("Own-data mutation refused".into())
            }
            _ => Ok(OwnDataReply::Unknown),
        }
    }
    async fn crypt(
        &self,
        id: &str,
        value: Vec<u8>,
        seal: bool,
        io: &mut impl PasswordsTransport,
    ) -> Result<OwnDataReply, String> {
        let target = self.target(id).await?;
        let state = self.service.state.lock().await;
        let app = self.owner.descriptor.namespace();
        io.check_live().map_err(|_| "Own-data owner changed")?;
        let _guard = admit(&self.service, &state, app)?;
        if self
            .service
            .app_registration_binding(&state, app)
            .map_err(|_| "Own-data registration changed")?
            .as_ref()
            != Some(&target.registration)
            || !state.resources.iter().any(|res| res == &target.resource)
        {
            return Err("Own-data resource changed".into());
        }
        let key = self
            .service
            .state_key
            .as_ref()
            .ok_or("Own-data key unavailable")?;
        let key = derive_app_data_key(key, app, id);
        let encoded = if seal {
            seal_app_data(&key, value)
        } else {
            open_app_data(&key, value)
        }?;
        Ok(OwnDataReply::Value(encoded))
    }
}
enum OwnDataReply {
    Applied,
    Absent,
    Value(Vec<u8>),
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;
    fn principal(package: &str, signer: u8, uid: u32) -> LocalPackagePrincipal {
        LocalPackagePrincipal {
            package_name: package.into(),
            uid,
            signer_sha256: vec![char::from(signer).to_string().repeat(64)],
        }
    }
    fn frame(op: u8, fields: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![op];
        for field in fields {
            out.extend_from_slice(&(field.len() as u32).to_be_bytes());
            out.extend_from_slice(field);
        }
        out
    }
    #[cfg(feature = "gallery-owner-review")]
    #[test]
    fn gallery_is_pinned_to_exact_archive() {
        let mut phone = principal("app.itsmesamey.mygallery", b'a', 12345);
        assert!(OwnDataDescriptor::from_principal(&phone).is_err());
        phone.signer_sha256 = vec!["3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe".into()];
        let descriptor = OwnDataDescriptor::from_principal(&phone).unwrap();
        assert_eq!(descriptor.namespace(), "mygallery");
        assert!(reserved_namespace(descriptor.namespace()));
        assert!(descriptor.is_gallery());
        let id = "account-only-v1:mygallery-images-v1";
        assert!(descriptor.permits_resource(id));
        assert!(!descriptor.permits_resource("account-only-v1:other"));
        assert!(descriptor.registration_allowed(&descriptor.registration(id.into(), "MyGallery".into())));
        #[cfg(all(target_os = "linux", feature = "desktop-owned-data"))]
        {
            use crate::service::desktop_own_data_identity::desktop_identity_fixture;
            let identity = desktop_identity_fixture("/usr/bin/mygallery", 0);
            let desktop = OwnDataDescriptor::desktop(&identity);
            assert_eq!(desktop.namespace(), descriptor.namespace());
            assert!(desktop.is_gallery());
            assert!(desktop.permits_resource(id));
            assert_ne!(desktop, descriptor);
        }
    }

    #[test]
    fn mydl_only_pinned_signer_and_exact_request_resource() {
        let mut app = principal(MYDL_PACKAGE, b'a', 12345);
        assert!(OwnDataDescriptor::from_principal(&app).is_err());
        app.signer_sha256 = vec![MYCAL_SIGNER.into()];
        let owner = OwnDataDescriptor::from_principal(&app).unwrap();
        assert!(owner.registration_allowed(&owner.registration(MYDL_RESOURCE.into(), "MyDL".into())));
        assert!(!owner.permits_resource(MYCAL_RESOURCE));
        #[cfg(all(target_os="linux", feature="desktop-owned-data"))]
        {
            use crate::service::desktop_own_data_identity::desktop_identity_fixture;
            let desktop = |uid| OwnDataDescriptor::desktop(&desktop_identity_fixture("/usr/bin/mydl-desktop", uid));
            assert_eq!(desktop(0), owner);
            assert_ne!(desktop(1000), owner);
        }
    }

    #[test]
    fn mycal_only_pinned_signer_and_exact_account_resource() {
        let mut phone = principal(MYCAL_PACKAGE, b'a', 12345);
        assert!(OwnDataDescriptor::from_principal(&phone).is_err());
        phone.signer_sha256 = vec![MYCAL_SIGNER.into()];
        let descriptor = OwnDataDescriptor::from_principal(&phone).unwrap();
        assert!(reserved_namespace(descriptor.namespace()));
        let reg = descriptor.registration(MYCAL_RESOURCE.into(), MYCAL_LABEL.into());
        assert!(descriptor.registration_allowed(&reg));
        assert_eq!(reg.metadata.get(OWNER_MARKER), Some(&descriptor.binding));
        assert!(!descriptor.registration_allowed(&descriptor.registration(
            MYCAL_RESOURCE.into(), "Other".into(),
        )));
        assert!(!descriptor.registration_allowed(&descriptor.registration(
            "account-only-v1:other".into(), MYCAL_LABEL.into(),
        )));
        phone.signer_sha256.push("f".repeat(64));
        assert!(OwnDataDescriptor::from_principal(&phone).is_err());
    }

    #[cfg(all(target_os = "linux", feature = "desktop-owned-data"))]
    #[test]
    fn mycal_fresh_pair_and_reinstall_share_only_the_verified_identity() {
        use crate::service::desktop_own_data_identity::desktop_identity_fixture;
        let mut phone = principal(MYCAL_PACKAGE, b'a', 12345);
        phone.signer_sha256 = vec![MYCAL_SIGNER.into()];
        let android = OwnDataDescriptor::from_principal(&phone).unwrap();
        phone.uid = 23456;
        assert_eq!(OwnDataDescriptor::from_principal(&phone).unwrap(), android);
        let desktop = OwnDataDescriptor::desktop(&desktop_identity_fixture("/usr/bin/MyCal", 0));
        assert_eq!(desktop, android);
        for (path, uid) in [("/usr/bin/MyCal", 1000), ("/opt/MyCal", 0), ("/usr/bin/mycal", 0)] {
            let other = OwnDataDescriptor::desktop(&desktop_identity_fixture(path, uid));
            assert_ne!(other.namespace(), android.namespace());
        }
        let account = "c".repeat(64);
        let mut state = ServiceState { local_public_key: account.clone(), ..Default::default() };
        assert!(android.check_current(&state, &account).is_ok());
        assert!(desktop.check_current(&state, &account).is_ok());
        let reg = android.registration(MYCAL_RESOURCE.into(), MYCAL_LABEL.into());
        let key = ResourceKey { app_id: android.namespace().into(), resource_id: reg.id };
        state.resource_owners.insert(resource_entity_id(&key), account.clone());
        state.apps.push(AppRecord {
            id: key.app_id.clone(), display_name: android.package.clone(), protocols: vec![],
        });
        state.resources.push(ResourceRecord {
            key, display_name: reg.display_name, kind: reg.kind,
            public_key: "e".repeat(64), metadata: reg.metadata,
        });
        assert!(desktop.check_current(&state, &account).is_ok());
        assert!(desktop.check_current(&state, &"d".repeat(64)).is_err());
        state.resources[0].metadata.remove(OWNER_MARKER);
        assert!(desktop.check_current(&state, &account).is_err());
    }

    #[test]
    fn wikidict_pinned_original_scope_no_alias_or_marker_rewrite() {
        let mut pinned = principal(WIKIDICT_NAMESPACE, b'a', 12345);
        assert!(OwnDataDescriptor::from_principal(&pinned).is_err());
        pinned.signer_sha256 = [WIKIDICT_SIGNER.to_string()].into_iter().collect();
        let descriptor = OwnDataDescriptor::from_principal(&pinned).unwrap();
        assert_eq!(descriptor.namespace(), WIKIDICT_NAMESPACE);
        assert!(reserved_namespace(WIKIDICT_NAMESPACE));
        let reg = descriptor.registration(WIKIDICT_RESOURCE.into(), "Learning".into());
        assert!(descriptor.registration_allowed(&reg));
        assert_eq!(reg.metadata.len(), 1);
        assert!(!descriptor.registration_allowed(&descriptor.registration("account-only-v1:other".into(), "Learning".into())));
        assert!(!descriptor.registration_allowed(&descriptor.registration(WIKIDICT_RESOURCE.into(), "Other".into())));
    }
    #[cfg(all(target_os = "linux", feature = "desktop-owned-data"))]
    mod live {
        use super::*;
        pub(super) struct Live;
        impl Read for Live {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                unreachable!()
            }
        }
        impl Write for Live {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                unreachable!()
            }
            fn flush(&mut self) -> std::io::Result<()> {
                unreachable!()
            }
        }
        impl PasswordsTransport for Live {
            fn check_live(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
    }
    #[cfg(all(target_os = "linux", feature = "desktop-owned-data"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mycal_android_and_linux_actors_share_one_private_store() {
        use crate::service::desktop_own_data_identity::desktop_identity_fixture;
        use futures::FutureExt;
        use live::Live;
        use std::panic::AssertUnwindSafe;

        let directory = tempfile::tempdir().unwrap();
        let service =
            CenteralService::open_with_state_key(directory.path().join("state"), Some([7; 32])).unwrap();
        let checked = AssertUnwindSafe(async {
            let account = "a".repeat(64);
            let local = "b".repeat(64);
            service.set_local_public_key(account.clone()).await.unwrap();
            {
                let mut state = service.state.lock().await;
                state.current_device_id = local.clone();
                state.devices = vec![DeviceRecord {
                    id: local.clone(),
                    name: "Test".into(),
                    platform: "test".into(),
                    added_at: 1,
                    last_seen_at: 1,
                    current: true,
                    revoked: false,
                }];
                service.persist(&state).unwrap();
            }
            let mut app = principal(MYCAL_PACKAGE, b'a', 12345);
            app.signer_sha256 = vec![MYCAL_SIGNER.into()];
            let phone = open(service.clone(), account, app).await.unwrap();
            let installed = desktop_identity_fixture("/usr/bin/MyCal", 0);
            let describe = || OwnDataOperation::Describe { id: MYCAL_RESOURCE.into() };
            let mut expected = b"ODR1\x01\0\0\0\x01\0\x14app.itsmesamey.mycal\0\x4downed-app-v1:".to_vec();
            expected.extend_from_slice(b"083911f338119dad5ea76e1d7969f438aa461eebe50b4526c507f8d57829a38d\x01");
            expected.extend_from_slice(&hex::decode("368b60d04bde291060365f5639d13450aba7ff0d9bd4a728e85c03ded415df3f").unwrap());
            expected.extend_from_slice(b"\x08mycal-v1\0");
            let copy = open_desktop(service.clone(), &desktop_identity_fixture("/opt/MyCal", 0)).await.unwrap();
            assert!(copy.execute(describe(), &mut Live).await.is_err());
            let wrong = OwnDataOperation::Describe { id: "account-only-v1:other".into() };
            assert!(phone.execute(wrong, &mut Live).await.is_err());
            assert!(matches!(phone.execute(describe(), &mut Live).await.unwrap(), OwnDataReply::Value(v) if v == expected));
            assert!(service.state.lock().await.resources.is_empty());
            let register = || OwnDataOperation::Register {
                id: MYCAL_RESOURCE.into(),
                label: "MyCal".into(),
            };
            let put = |value| OwnDataOperation::Put {
                id: MYCAL_RESOURCE.into(),
                key: format!("head/{local}"),
                value,
            };
            let get = || OwnDataOperation::Get {
                id: MYCAL_RESOURCE.into(),
                key: format!("head/{local}"),
            };

            assert!(matches!(
                phone.execute(register(), &mut Live).await.unwrap(),
                OwnDataReply::Applied
            ));
            assert!(matches!(
                phone.execute(put(b"[]".to_vec()), &mut Live).await.unwrap(),
                OwnDataReply::Applied
            ));
            let linux = open_desktop(service.clone(), &installed).await.unwrap();
            {
                let state = service.state.lock().await;
                let record = &state.resources[0];
                let revision = &state.account_entity_revisions.apps[&record.key.app_id];
                *expected.last_mut().unwrap() = 1;
                expected.extend_from_slice(&hex::decode(&record.public_key).unwrap());
                expected.extend_from_slice(&(revision.len() as u16).to_be_bytes());
                expected.extend_from_slice(revision.as_bytes());
            }
            for actor in [&phone, &linux] {
                assert!(matches!(actor.execute(describe(), &mut Live).await.unwrap(), OwnDataReply::Value(v) if v == expected));
            }
            assert!(matches!(
                linux.execute(register(), &mut Live).await.unwrap(),
                OwnDataReply::Applied
            ));
            assert!(
                matches!(linux.execute(get(), &mut Live).await.unwrap(), OwnDataReply::Value(v) if v == b"[]")
            );
            let head = format!(r#"["{}"]"#, "c".repeat(64)).into_bytes();
            assert!(matches!(
                linux.execute(put(head.clone()), &mut Live).await.unwrap(),
                OwnDataReply::Applied
            ));
            assert!(
                matches!(phone.execute(get(), &mut Live).await.unwrap(), OwnDataReply::Value(v) if v == head)
            );
            let state = service.state.lock().await;
            assert_eq!(state.apps.len(), 1);
            assert_eq!(state.resources.len(), 1);
        })
        .catch_unwind()
        .await;
        service.local_integrations.shutdown().await.unwrap();
        service.controlled.stop();
        service.relay_tasks.close();
        service.pairing_invite_tasks.close();
        service.controlled.join().await;
        service.relay_tasks.shutdown().await;
        service.pairing_invite_tasks.shutdown().await;
        service.backends.shutdown().await.unwrap();
        if let Err(error) = checked {
            std::panic::resume_unwind(error);
        }
    }
    #[cfg(all(target_os="linux",feature="desktop-owned-data"))]
    #[tokio::test(flavor="multi_thread",worker_threads=4)]
    #[ignore="actual canonical WikiDict executable and exact DSO in owned private namespace"]
    async fn actual_canonical_wikidict_historical_resource_continuity(){
        use futures::FutureExt;
        use std::{panic::AssertUnwindSafe,process::Command};
        use live::Live;
        let directory=tempfile::tempdir().unwrap();
        let service=CenteralService::open_with_state_key(directory.path().join("state"),Some([7;32])).unwrap();
        let checked=AssertUnwindSafe(async{
            let account="a".repeat(64);let local="b".repeat(64);
            service.set_local_public_key(account.clone()).await.unwrap();
            {
                let mut state=service.state.lock().await;
                state.current_device_id=local.clone();
                state.devices=vec![DeviceRecord{id:local,name:"Owned fixture".into(),platform:"test".into(),added_at:1,last_seen_at:1,current:true,revoked:false}];
                service.persist(&state).unwrap();
            }
            let original=open_descriptor(service.clone(),account.clone(),OwnDataDescriptor::wikidict(),None).await.unwrap();
            assert!(matches!(original.execute(OwnDataOperation::Register{id:WIKIDICT_RESOURCE.into(),label:"Learning".into()},&mut Live).await.unwrap(),OwnDataReply::Applied));
            assert!(matches!(original.mutate(WIKIDICT_RESOURCE,KvMutation::Put{key:"owned-fixture-head".into(),value:b"historic learning data".to_vec()},&mut Live).await.unwrap(),OwnDataReply::Applied));
            let before={let state=service.state.lock().await;(state.apps.clone(),state.resources.clone())};
            drop(original);
            let runtime=directory.path().join("runtime");
            std::fs::create_dir(&runtime).unwrap();
            let endpoint=runtime.join("centeral/endpoint.json");
            let executable=PathBuf::from("/usr/bin/wikidict");
            let metadata=std::fs::symlink_metadata(&executable).unwrap();
            use std::os::unix::fs::MetadataExt;
            assert!(metadata.is_file()&&metadata.uid()==0&&std::fs::canonicalize(&executable).unwrap()==executable);
            assert_eq!(hex::encode(Sha256::digest(std::fs::read(&executable).unwrap())),std::env::var("MYSYNC_WIKIDICT_PROBE_SHA").unwrap());
            let library=PathBuf::from(std::env::var_os("MYSYNC_ABI_LIBRARY_DIR").unwrap());
            let loaded=std::fs::canonicalize(library.join("libmysync.so.1")).unwrap();
            assert_eq!(hex::encode(Sha256::digest(std::fs::read(&loaded).unwrap())),std::env::var("MYSYNC_ABI_LIBRARY_SHA").unwrap());
            let server=centeral_sdk::Server::bind(&endpoint,service.clone()).await.unwrap();
            let (stop,stopped)=tokio::sync::oneshot::channel::<()>();
            let running=tokio::spawn(server.run_until(async{let _=stopped.await;}));
            let child=tokio::task::spawn_blocking(move||Command::new(executable).env_clear().env("XDG_RUNTIME_DIR",runtime)
                .env("LD_LIBRARY_PATH",library).env("MYSYNC_EXPECTED_LIBRARY",loaded).status());
            let outcome=child.await.unwrap();
            let _=stop.send(());running.await.unwrap().unwrap();
            assert!(outcome.unwrap().success());
            let actor=open_descriptor(service.clone(),account,OwnDataDescriptor::wikidict(),None).await.unwrap();
            let OwnDataReply::Value(bytes)=actor.execute(OwnDataOperation::Get{id:WIKIDICT_RESOURCE.into(),key:"owned-fixture-head".into()},&mut Live).await.unwrap()else{panic!("Historic value unavailable")};
            assert_eq!(bytes,b"retained learning data");
            let state=service.state.lock().await;
            assert_eq!(state.apps,before.0);assert_eq!(state.resources,before.1);
            assert_eq!(state.apps[0].id,WIKIDICT_NAMESPACE);assert_eq!(state.resources[0].key.resource_id,WIKIDICT_RESOURCE);
        }).catch_unwind().await;
        service.local_integrations.shutdown().await.unwrap();
        service.controlled.stop();service.relay_tasks.close();service.pairing_invite_tasks.close();
        service.controlled.join().await;service.relay_tasks.shutdown().await;service.pairing_invite_tasks.shutdown().await;
        service.backends.shutdown().await.unwrap();
        if let Err(error)=checked{std::panic::resume_unwind(error);}
    }
    #[test]
    fn stable_signer_namespace_no_uid_or_claimed_app_alias() {
        let first =
            OwnDataDescriptor::from_principal(&principal("dev.unknown", b'a', 12345)).unwrap();
        let linked =
            OwnDataDescriptor::from_principal(&principal("dev.unknown", b'a', 23456)).unwrap();
        let new_signer =
            OwnDataDescriptor::from_principal(&principal("dev.unknown", b'b', 12345)).unwrap();
        let other =
            OwnDataDescriptor::from_principal(&principal("dev.foreign", b'a', 12345)).unwrap();
        assert_eq!(first, linked);
        assert_eq!(first.namespace(), new_signer.namespace());
        assert_ne!(first.binding, new_signer.binding);
        assert_ne!(first.namespace(), other.namespace());
        for reserved in [
            "dev.mypass",
            "dev.mykb",
            "app.itsmesamey.mykb",
            "app.itsmesamey.mypass",
            "app.itsmesamey.mysync",
            "org.smallthingz.mypass",
            "com.smallthingz.centeral.files",
            "owned-app-v1:x",
            "../dev.foreign",
        ] {
            assert!(OwnDataDescriptor::from_principal(&principal(reserved, b'a', 12345)).is_err());
        }
        let mut state = ServiceState {
            local_public_key: "c".repeat(64),
            ..Default::default()
        };
        assert!(first.check_current(&state, &"c".repeat(64)).is_ok());
        assert!(first.check_current(&state, &"d".repeat(64)).is_err());
        state.apps.push(AppRecord {
            id: "dev.unknown".into(),
            display_name: "Old".into(),
            protocols: vec![],
        });
        assert!(first.check_current(&state, &"c".repeat(64)).is_err());
        state.apps.clear();
        let record = ResourceRecord {
            key: ResourceKey {
                app_id: first.namespace().into(),
                resource_id: "account-only-v1:settings".into(),
            },
            display_name: "Settings".into(),
            kind: ResourceKind::KeyValue,
            public_key: "e".repeat(64),
            metadata: first
                .registration("account-only-v1:settings".into(), "Settings".into())
                .metadata,
        };
        state
            .resource_owners
            .insert(resource_entity_id(&record.key), "c".repeat(64));
        state.resources.push(record);
        state.apps.push(AppRecord {
            id: first.namespace().into(),
            display_name: first.package.clone(),
            protocols: vec![],
        });
        assert!(first.check_current(&state, &"c".repeat(64)).is_ok());
        assert!(new_signer.check_current(&state, &"c".repeat(64)).is_err());
        state.apps[0].protocols.push("privileged".into());
        assert!(first.check_current(&state, &"c".repeat(64)).is_err());
    }
    #[test]
    fn bounded_typed_grammar_and_opaque_payload() {
        let owner =
            OwnDataDescriptor::from_principal(&principal("dev.unknown", b'a', 12345)).unwrap();
        let put = frame(3, &[b"settings", b"one", b"\0\xff\x80"]);
        let op = OwnDataOperation::decode(&mut put.as_slice()).unwrap();
        assert!(
            matches!(owner.request(op),Request::KvPut{resource_id,key,value} if resource_id=="account-only-v1:settings"&&key=="one"&&value==[0,255,128])
        );
        let registration = frame(1, &[b"settings", b"Settings"]);
        let op = OwnDataOperation::decode(&mut registration.as_slice()).unwrap();
        assert!(
            matches!(owner.request(op),Request::RegisterResource(reg) if reg.kind==ResourceKind::KeyValue&&reg.metadata.get(OWNER_MARKER)==Some(&owner.binding)&&reg.metadata.len()==2)
        );
        for invalid in [
            frame(8, &[]),
            frame(1, &[b"../dev.mypass", b"vault"]),
            frame(2, &[b"account-only-v1:mypass", b"one"]),
            frame(3, &[b"settings", b"one"]),
        ] {
            assert!(OwnDataOperation::decode(&mut invalid.as_slice()).is_err());
        }
        let mut oversized = frame(3, &[b"settings", b"one"]);
        oversized.extend_from_slice(&((MAX_LOCAL_BINARY_PAYLOAD_BYTES + 1) as u32).to_be_bytes());
        assert!(OwnDataOperation::decode(&mut oversized.as_slice()).is_err());
        let value = vec![0xa5; MAX_LOCAL_BINARY_PAYLOAD_BYTES];
        let valid = frame(3, &[b"settings", b"one", &value]);
        assert!(
            matches!(owner.request(OwnDataOperation::decode(&mut valid.as_slice()).unwrap()),Request::KvPut{value:actual,..} if actual==value)
        );
    }
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_owned_fd_real_storage_raw_spoof_and_epoch_retirement() {
        use futures::FutureExt;
        use std::panic::AssertUnwindSafe;
        use std::{
            io::{Read, Write},
            os::unix::net::UnixStream,
            time::Duration,
        };
        struct Socket(UnixStream);
        impl Read for Socket {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(b)
            }
        }
        impl Write for Socket {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.write(b)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.0.flush()
            }
        }
        impl PasswordsTransport for Socket {
            fn check_live(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        async fn exchange(
            service: &CenteralService,
            principal: LocalPackagePrincipal,
            command: Option<Vec<u8>>,
            retire: bool,
        ) -> (Vec<u8>, Result<(), String>) {
            exchange_version(service,principal,command,retire,None).await
        }
        async fn exchange_version(
            service: &CenteralService,
            principal: LocalPackagePrincipal,
            command: Option<Vec<u8>>,
            retire: bool,
            epoch: Option<u8>,
        ) -> (Vec<u8>, Result<(), String>) {
            let descriptor=OwnDataDescriptor::from_principal(&principal).unwrap();
            let exchange = open_descriptor(service.clone(), "a".repeat(64), descriptor,
                epoch.map(|_|"c".repeat(64)))
                .await
                .unwrap();
            let retirement = exchange.retirement();
            let (mut client, server) = UnixStream::pair().unwrap();
            for stream in [&client, &server] {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
            }
            let runtime = tokio::runtime::Handle::current();
            let worker = tokio::task::spawn_blocking(move || {
                runtime.block_on(exchange.serve(&mut Socket(server)))
            });
            let request = tokio::task::spawn_blocking(move || {
                let mut header = [0; 196];
                let length=if epoch.is_some(){196}else{132};
                client.read_exact(&mut header[..length]).unwrap();
                assert_eq!(&header[..4], if epoch.is_some(){b"ORE2"}else{b"ORE1"});
                assert_eq!(&header[4..68], &[b'a'; 64]);
                assert_eq!(&header[68..132], &[b'b'; 64]);
                if epoch.is_some(){assert_eq!(&header[132..],&[b'c';64]);}
                if retire {
                    retirement.retire();
                }
                if let (Some(epoch),Some(command))=(epoch,command.as_ref()) {
                    let mut request=vec![2];
                    request.extend_from_slice(&[b'a';64]);
                    request.extend_from_slice(&[epoch;64]);
                    request.extend_from_slice(&(command.len() as u32).to_be_bytes());
                    request.extend_from_slice(command);
                    client.write_all(&request).unwrap();
                } else if let Some(command) = command {
                    client.write_all(&[2]).unwrap();
                    client.write_all(&[b'a'; 64]).unwrap();
                    client
                        .write_all(&(command.len() as u32).to_be_bytes())
                        .unwrap();
                    client.write_all(&command).unwrap();
                } else {
                    client.write_all(&[0]).unwrap();
                }
                let mut out = Vec::new();
                if let Err(error) = client.read_to_end(&mut out) {
                    assert!(out.is_empty() && error.kind() == std::io::ErrorKind::ConnectionReset);
                }
                out
            });
            let result = request.await.unwrap();
            (result, worker.await.unwrap())
        }
        let directory = tempfile::tempdir().unwrap();
        let service =
            CenteralService::open_with_state_key(directory.path().to_path_buf(), Some([7; 32]))
                .unwrap();
        let checked = AssertUnwindSafe(async {
            service.set_local_public_key("a".repeat(64)).await.unwrap();
            {
                let mut state = service.state.lock().await;
                state.current_device_id = "b".repeat(64);
                state.devices = vec![DeviceRecord {
                    id: "b".repeat(64),
                    name: "Owned".into(),
                    platform: "test".into(),
                    added_at: 1,
                    last_seen_at: 1,
                    current: true,
                    revoked: false,
                }];
                service.persist(&state).unwrap();
            }
            let app = principal("dev.unknown", b'a', 12345);
            let descriptor = OwnDataDescriptor::from_principal(&app).unwrap();
            let (out, result) = exchange(&service, app.clone(), None, false).await;
            assert!(out.is_empty() && result.is_ok());
            assert!(service.state.lock().await.apps.is_empty());
            let (out,result)=exchange_version(&service,app.clone(),None,false,Some(b'c')).await;
            assert!(out.is_empty()&&result.is_ok());
            let (out,result)=exchange_version(&service,app.clone(),Some(frame(1,&[b"settings",b"Stale"])),false,Some(b'd')).await;
            assert!(out.is_empty()&&result.is_err());
            let (out,result)=exchange_version(&service,app.clone(),Some(frame(1,&[b"settings",b"Retired"])),true,Some(b'c')).await;
            assert!(out.is_empty()&&result.is_err());
            assert!(service.state.lock().await.apps.is_empty());
            let (ore2_roster,result)=exchange_version(&service,app.clone(),Some(vec![7]),false,Some(b'c')).await;
            assert!(result.is_ok());
            let (roster, result) = exchange(&service, app.clone(), Some(vec![7]), false).await;
            assert!(result.is_ok());
            let mut expected = vec![2, 0, 0, 0, 66, 0, 1];
            expected.extend_from_slice(&[b'b'; 64]);
            assert_eq!(roster, expected);
            assert_eq!(ore2_roster, expected);
            assert!(service.state.lock().await.apps.is_empty());
            assert!(matches!(
                service
                    .handle(
                        descriptor.namespace(),
                        Request::RegisterResource(
                            descriptor
                                .registration("account-only-v1:settings".into(), "Fake".into())
                        )
                    )
                    .await,
                Response::Error { .. }
            ));
            let (out, result) = exchange(
                &service,
                app.clone(),
                Some(frame(1, &[b"settings", b"Settings"])),
                false,
            )
            .await;
            assert_eq!(out, [1]);
            assert!(result.is_ok());
            let first = {
                let state = service.state.lock().await;
                descriptor.check_current(&state, &"a".repeat(64)).unwrap();
                assert_eq!(state.apps.len(), 1);
                assert_eq!(state.resources.len(), 1);
                state.resources[0].clone()
            };
            assert!(
                open(
                    service.clone(),
                    "a".repeat(64),
                    principal("dev.unknown", b'f', 12345)
                )
                .await
                .is_err()
            );
            assert!(matches!(
                service
                    .handle(
                        descriptor.namespace(),
                        Request::KvGet {
                            resource_id: first.key.resource_id.clone(),
                            key: "one".into()
                        }
                    )
                    .await,
                Response::Error { .. }
            ));
            let data = vec![0xa5; MAX_LOCAL_BINARY_PAYLOAD_BYTES];
            let (out, result) = exchange(
                &service,
                app.clone(),
                Some(frame(3, &[b"settings", b"one", &data])),
                false,
            )
            .await;
            assert_eq!(out, [1]);
            assert!(result.is_ok());
            let (out, result) = exchange(
                &service,
                app.clone(),
                Some(frame(2, &[b"settings", b"one"])),
                false,
            )
            .await;
            assert!(result.is_ok());
            assert_eq!(out[0], 2);
            assert_eq!(
                u32::from_be_bytes(out[1..5].try_into().unwrap()) as usize,
                data.len()
            );
            assert_eq!(&out[5..], data);
            let before = service.state.lock().await.kv_revision_sequences.clone();
            let before_mutation = service
                .state
                .lock()
                .await
                .resource_mutation_sequences
                .clone();
            // This callback runs at the real shared actor's last admission
            // point, not merely when the command was parsed.
            struct CommitProbe<'a> {
                service: &'a CenteralService,
                reject: bool,
                checks: usize,
                held: Vec<crate::backend::PreparedCompletionAppend>,
            }
            impl Read for CommitProbe<'_> {
                fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                    unreachable!("no transport read during commitment")
                }
            }
            impl Write for CommitProbe<'_> {
                fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                    unreachable!("no response during commitment")
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    unreachable!("no response during commitment")
                }
            }
            impl PasswordsTransport for CommitProbe<'_> {
                fn check_live(&mut self) -> std::io::Result<()> {
                    self.checks += 1;
                    if self.reject {
                        return Err(std::io::Error::other("original OS epoch changed"));
                    }
                    while let Ok(slot) = self.service.backends.try_prepare_completion_append(
                        PathBuf::from("synthetic-uncommitted-own-data"),
                        vec![1],
                    ) {
                        self.held.push(slot);
                        assert!(self.held.len() <= 64);
                    }
                    assert_eq!(self.held.len(), 64);
                    Ok(())
                }
            }
            for reject in [true, false] {
                let actor = open(service.clone(), "a".repeat(64), app.clone())
                    .await
                    .unwrap();
                let mut probe = CommitProbe {
                    service: &service,
                    reject,
                    checks: 0,
                    held: vec![],
                };
                let outcome = actor
                    .execute(
                        OwnDataOperation::Put {
                            id: first.key.resource_id.clone(),
                            key: "one".into(),
                            value: b"must not append".to_vec(),
                        },
                        &mut probe,
                    )
                    .await;
                assert!(outcome.is_err());
                assert_eq!(probe.checks, 1);
                drop(probe);
                drop(actor);
                let state = service.state.lock().await;
                assert_eq!(state.kv_revision_sequences, before);
                assert_eq!(state.resource_mutation_sequences, before_mutation);
            }
            let (out, result) = exchange(
                &service,
                app.clone(),
                Some(frame(3, &[b"settings", b"one", b"retired"])),
                true,
            )
            .await;
            assert!(out.is_empty() && result.is_err());
            assert_eq!(service.state.lock().await.kv_revision_sequences, before);
            let mut malformed = frame(3, &[b"settings", b"one", b"bad"]);
            malformed.push(0);
            let (out, result) = exchange(&service, app.clone(), Some(malformed), false).await;
            assert!(out.is_empty() && result.is_err());
            assert_eq!(service.state.lock().await.kv_revision_sequences, before);
            // Existing vetted account-only sealing, not an extra transport.
            let (sealed, result) = exchange(
                &service,
                app.clone(),
                Some(frame(5, &[b"settings", b"opaque"])),
                false,
            )
            .await;
            assert!(result.is_ok());
            assert_eq!(sealed[0], 2);
            let (opened, result) = exchange(
                &service,
                app.clone(),
                Some(frame(6, &[b"settings", &sealed[5..]])),
                false,
            )
            .await;
            assert!(result.is_ok());
            assert_eq!(&opened[5..], b"opaque");
            let (out, result) = exchange(
                &service,
                app.clone(),
                Some(frame(4, &[b"settings", b"one"])),
                false,
            )
            .await;
            assert_eq!(out, [1]);
            assert!(result.is_ok());
            let (out, result) =
                exchange(&service, app, Some(frame(2, &[b"settings", b"one"])), false).await;
            assert_eq!(out, [3]);
            assert!(result.is_ok());
            let state = service.state.lock().await;
            assert_eq!(state.resources, [first]);
            assert_eq!(state.apps.len(), 1);
        })
        .catch_unwind()
        .await;
        service.local_integrations.shutdown().await.unwrap();
        service.controlled.stop();
        service.relay_tasks.close();
        service.pairing_invite_tasks.close();
        service.controlled.join().await;
        service.relay_tasks.shutdown().await;
        service.pairing_invite_tasks.shutdown().await;
        service.backends.shutdown().await.unwrap();
        if let Err(error) = checked {
            std::panic::resume_unwind(error);
        }
    }
}

#[cfg(all(test, target_os="linux", feature="desktop-owned-data", feature="gallery-owner-review"))]
pub(in crate::service) async fn gallery_fixture(
    service: CenteralService, account: &str, phone: bool, op: OwnDataOperation,
) -> Result<Option<Vec<u8>>, String> {
    struct Live;
    impl Read for Live {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> { unreachable!() }
    }
    impl Write for Live {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> { unreachable!() }
        fn flush(&mut self) -> std::io::Result<()> { unreachable!() }
    }
    impl PasswordsTransport for Live {
        fn check_live(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let exchange = if phone {
        open(service, account.into(), LocalPackagePrincipal {
            package_name: "app.itsmesamey.mygallery".into(),
            uid: 12345,
            signer_sha256: vec!["3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe".into()],
        }).await?
    } else {
        let identity = crate::service::desktop_own_data_identity::desktop_identity_fixture("/usr/bin/mygallery", 0);
        open_desktop(service, &identity).await?
    };
    exchange.verify().await?;
    let reply = exchange.execute(op, &mut Live).await?;
    exchange.verify().await?;
    match reply {
        OwnDataReply::Applied => Ok(Some(vec![])),
        OwnDataReply::Absent => Ok(None),
        OwnDataReply::Value(value) => Ok(Some(value)),
        OwnDataReply::Unknown => Err("Gallery settlement unknown".into()),
    }
}

#[cfg(test)]
mod ordinary_resource_event_fanout_tests {
    use super::*;
    #[test]
    fn exact_ordinary_resource_only_owner_queue_and_rollback() {
        let account="c".repeat(64);
        let principal=LocalPackagePrincipal{package_name:MYDL_PACKAGE.into(),uid:12345,signer_sha256:vec![MYCAL_SIGNER.into()]};
        let owner=OwnDataDescriptor::from_principal(&principal).unwrap();
        let reg=owner.registration(MYDL_RESOURCE.into(),"MyDL".into());
        let key=ResourceKey{app_id:owner.namespace().into(),resource_id:reg.id};
        let mut state=ServiceState{local_public_key:account.clone(),..Default::default()};
        state.apps.push(AppRecord{id:key.app_id.clone(),display_name:MYDL_PACKAGE.into(),protocols:vec![]});
        state.apps.push(AppRecord{id:"ordinary.other".into(),display_name:"ordinary.other".into(),protocols:vec![]});
        state.resource_owners.insert(resource_entity_id(&key),account.clone());
        let resource=ResourceRecord{key:key.clone(),display_name:reg.display_name,kind:reg.kind,public_key:"e".repeat(64),metadata:reg.metadata};
        state.resources.push(resource.clone());
        assert!(owner.check_current(&state,&account).is_ok());
        assert!(ordinary_resource_event_owner_only(&state,&resource));
        // Pre-existing foreign queue history is not rewritten/pruned.
        push_event(&mut state,"ordinary.other",Event::ResourceChanged(resource.clone()));
        let old_seq=state.next_event_sequence;let old_bytes=state.event_total_bytes;
        let old_foreign=state.events.get("ordinary.other").unwrap().clone();
        let rollback=broadcast_event_with_rollback(&mut state,Event::ResourceChanged(resource.clone()));
        assert_eq!(state.next_event_sequence,old_seq+1);
        assert_eq!(state.events.get(owner.namespace()).unwrap().len(),1);
        assert_eq!(state.events.get("ordinary.other").unwrap(),&old_foreign);
        restore_broadcast_events(&mut state,rollback);
        assert_eq!(state.next_event_sequence,old_seq);assert_eq!(state.event_total_bytes,old_bytes);
        assert!(!state.events.contains_key(owner.namespace()));
        assert_eq!(state.events.get("ordinary.other").unwrap(),&old_foreign);
        broadcast_event(&mut state,Event::ResourceChanged(resource.clone()));
        assert_eq!(state.events.get(owner.namespace()).unwrap().len(),1);
        assert_eq!(state.events.get("ordinary.other").unwrap(),&old_foreign);
        // Exact malformed, foreign, duplicate, pending and shared negatives
        // keep the original broadcast contract, including other app queues.
        state.resource_owners.insert(resource_entity_id(&key),"d".repeat(64));
        assert!(!ordinary_resource_event_owner_only(&state,&resource));
        let rollback=broadcast_event_with_rollback(&mut state,Event::ResourceChanged(resource.clone()));
        assert_eq!(state.events.get("ordinary.other").unwrap().len(),2);
        restore_broadcast_events(&mut state,rollback);
        state.resource_owners.insert(resource_entity_id(&key),account.clone());
        state.pending_resource_deletions.push(key.clone());
        assert!(!ordinary_resource_event_owner_only(&state,&resource));
        state.pending_resource_deletions.clear();
        state.resources.push(resource.clone());
        assert!(!ordinary_resource_event_owner_only(&state,&resource));
        state.resources.pop();
        state.apps[0].protocols.push("foreign.protocol".into());
        assert!(!ordinary_resource_event_owner_only(&state,&resource));
        state.apps[0].protocols.clear();
        state.resources[0].metadata.insert(OWNER_MARKER.into(),"bad".into());
        assert!(!ordinary_resource_event_owner_only(&state,&state.resources[0]));
        state.resources[0]=resource.clone();
        state.groups.push(GroupRecord{id:"synthetic-group".into(),name:"Synthetic".into(),members:vec![],resources:vec![key],created_at:1});
        assert!(!ordinary_resource_event_owner_only(&state,&resource));
        state.groups.clear();
        assert!(ordinary_resource_event_owner_only(&state,&resource));
    }
}
