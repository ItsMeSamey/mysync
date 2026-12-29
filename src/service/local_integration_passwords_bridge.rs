//! Trusted in-process, typed MyPass legacy dialogue. No caller-supplied
//! resource/route/revision, no generic Provider Request.
use super::*;
use std::io::{Read, Write};
use centeral_sdk::resource_exchange;

/// Private same-process transport; check_live revalidates original Android
/// caller, provider and deadline. No caller-provided endpoint enters native.
pub trait PasswordsTransport: Read + Write {
    fn check_live(&mut self) -> std::io::Result<()>;
    /// Only the actual Android local typed descriptor may implement these.
    fn enter_reviewed_mode(&mut self)->std::io::Result<()> { self.check_live() }
    fn write_local_resume_receipt(&mut self)->std::io::Result<bool> { Ok(false) }
}

pub struct PasswordsExchange {
    service: CenteralService,
    reader: passwords::Reading,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

impl LocalIntegrationController {
    pub fn valid_mobile_passwords_grant(policy: &LocalIntegrationPolicy) -> bool {
        passwords::valid_policy(policy)
            && policy.scopes.len() == 1
            && policy
                .scopes
                .contains(&LocalIntegrationScope::PasswordsSync)
    }

    /// Trusted same-process explicit settings review. Native package and
    /// provider binding are checked by the JNI entry, account again here.
    pub async fn passwords_review(
        &self,
        account: String,
        principal: LocalPackagePrincipal,
    ) -> Result<serde_json::Value, String> {
        if principal.package_name != "dev.mypass" || !principal.valid() {
            return Err("Passwords principal unavailable".into());
        }
        let service = self
            .service(false)
            .map_err(|_| "Original Provider unavailable")?;
        let state = service.state.lock().await;
        if state.local_public_key != account {
            return Err("Passwords account changed".into());
        }
        passwords::review_metadata_locked(service, &state)
    }

    // The JNI caller has already checked the current Android UID/package,
    // signature, account and Provider generation. Native still validates
    // the exact original applied authorization and resource/roster.
    pub async fn open_passwords_exchange(
        &self,
        account: String,
        authorization: LocalPackageAuthorization,
    ) -> Result<PasswordsExchange, String> {
        let service = self
            .service(false)
            .map_err(|_| "Original Provider unavailable")?
            .clone();
        open_exchange(service, account, authorization).await
    }
    /// Trusted in-process FGS subscription; same original reviewed package
    /// admission as the resource exchange, but no snapshot or writer lease.
    pub async fn subscribe_passwords_resource_wake(
        &self, account: String, authorization: LocalPackageAuthorization,
    ) -> Result<passwords::PasswordsResourceWake, String> {
        let mut service = self.service(false).map_err(|_| "Original Provider unavailable")?.clone();
        if authorization.principal.package_name != "dev.mypass" || !authorization.principal.valid() {
            return Err("Original package owner unavailable".into());
        }
        let owner = service.local_integrations.admission(&account, &authorization)
            .map_err(|_| "Original resource review unavailable")?;
        if !Self::valid_mobile_passwords_grant(&owner.policy) {
            return Err("Original resource review unavailable".into());
        }
        service.local_package_principal = Some(authorization.principal);
        service.local_package_cleanup = false;
        service.local_package_owner = Some(owner);
        let state_owner = service.clone();
        let state = state_owner.state.lock().await;
        if state.local_public_key != account { return Err("Original resource account changed".into()); }
        passwords::PasswordsResourceWake::capture(service, &state)
    }
}

/// Same exact provider/account and device; local identity/resume requires
/// no peer roster or resource review. Only mode 1 may open the original
/// native reviewed data exchange after explicit account confirmation.
pub struct PasswordsLocalDialogue {
    service:CenteralService,
    account:String,
    local:String,
    authorization:LocalPackageAuthorization,
    mobile_epoch:String,
}
impl LocalIntegrationController {
    pub async fn open_passwords_local_dialogue(&self,account:String,authorization:LocalPackageAuthorization,mobile_epoch:String)->Result<PasswordsLocalDialogue,String>{
        if authorization.principal.package_name!="dev.mypass"||!authorization.principal.valid(){
            return Err("Local resource identity unavailable".into());
        }
        let service=self.service(false).map_err(|_|"Original Provider unavailable")?.clone();
        open_local_dialogue(service,account,authorization,mobile_epoch).await
    }
}
pub(super) async fn open_local_dialogue(service:CenteralService,account:String,authorization:LocalPackageAuthorization,mobile_epoch:String)->Result<PasswordsLocalDialogue,String>{
    if !hex(&mobile_epoch,64){return Err("Original mobile Provider owner invalid".into());}
    if authorization.principal.package_name!="dev.mypass"||!authorization.principal.valid(){
        return Err("Local resource identity unavailable".into());
    }
    let local={
        let state=service.state.lock().await;
        local_dialogue_device(&service,&state,&account)?
    };
    Ok(PasswordsLocalDialogue{service,account,local,authorization,mobile_epoch})
}
fn local_dialogue_device(service:&CenteralService,state:&ServiceState,account:&str)->Result<String,String>{
    if service.local_integrations.closed.load(Ordering::Acquire)||state.local_public_key!=account||!hex(account,64){
        return Err("Original local account unavailable".into());
    }
    let mut current=state.devices.iter().filter(|row|row.current&&!row.revoked);
    let local=current.next().ok_or("Original local device unavailable")?.id.clone();
    if !hex(&local,64)||state.current_device_id!=local||current.next().is_some(){
        return Err("Original local device unavailable".into());
    }
    Ok(local)
}
impl PasswordsLocalDialogue {
    pub async fn serve(self,io:&mut impl PasswordsTransport)->Result<(),String>{
        let closed=|_|"Resource exchange closed";
        io.check_live().map_err(closed)?;
        resource_exchange::write_android_identity(io,&self.account,&self.local,&self.mobile_epoch)?;
        let mode=resource_exchange::read_android_confirmation_mode_checked(io,&[resource_exchange::REVIEWED_WRITER_EXCHANGE,resource_exchange::LOCAL_UNLOCKED_RESUME],&self.account,&self.mobile_epoch,|original| original.check_live().map_err(closed))?;
        io.check_live().map_err(closed)?;
        {
            let state=self.service.state.lock().await;
            if local_dialogue_device(&self.service,&state,&self.account)?!=self.local{
                return Err("Original local device changed".into());
            }
        }
        match mode {
            resource_exchange::IDENTITY_ONLY=>Ok(()),
            resource_exchange::LOCAL_UNLOCKED_RESUME=>{
                // No native copy of the nonce. Original Kotlin owner checks
                // exact screen/account/install epoch and writes one receipt.
                if !io.write_local_resume_receipt().map_err(closed)?{
                    io.write_all(&[0]).map_err(closed)?;
                    io.flush().map_err(closed)?;
                }
                Ok(())
            }
            resource_exchange::REVIEWED_WRITER_EXCHANGE=>{
                if self.authorization.policy.is_none(){return Err("Original resource review unavailable".into());}
                io.enter_reviewed_mode().map_err(closed)?;
                let exchange=open_exchange(self.service,self.account,self.authorization).await?;
                exchange.serve_confirmed(io).await
            }
            _=>Err("Resource exchange mode unavailable".into()),
        }
    }
}

// Both the trusted controller and owned synthetic fixture use this exact
// admission. No fake authorization path for regression tests.
pub(super) async fn open_exchange(
    mut service: CenteralService,
    account: String,
    authorization: LocalPackageAuthorization,
) -> Result<PasswordsExchange, String> {
    if authorization.principal.package_name != "dev.mypass" {
        return Err("Passwords principal unavailable".into());
    }
    let owner = service
        .local_integrations
        .admission(&account, &authorization)
        .map_err(|_| "Passwords review unavailable")?;
    if !LocalIntegrationController::valid_mobile_passwords_grant(&owner.policy) {
        return Err("Passwords review unavailable".into());
    }
    let slot = owner
        .slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| "Passwords synchronization busy")?;
    service.local_package_principal = Some(authorization.principal);
    service.local_package_cleanup = false;
    service.local_package_owner = Some(owner);
    let reader = {
        let state = service.state.lock().await;
        if state.local_public_key != account {
            return Err("Passwords account changed".into());
        }
        passwords::Reading::start(&service, &state)?
    };
    Ok(PasswordsExchange {
        service,
        reader,
        _slot: slot,
    })
}

impl PasswordsExchange {
    /// Metadata only, no resume token or credential. Verify the same
    /// original owner and review, even for the identity-only legacy call.
    pub async fn identity(&self) -> Result<(), String> {
        let state = self.service.state.lock().await;
        self.reader.header(&self.service, &state)?;
        Ok(())
    }

    /// Only a trusted dedicated connection worker with a finite deadline,
    /// current-package fence and shutdown on retirement may invoke this.
    /// The transport's blocking reads/writes run on that worker, not on the
    /// provider actor. Native futures are polled from the worker's block_on.
    /// Output callbacks have no shared State or owner slot locks held.
    /// A caller losing the response must not or cannot replay this lease.
    pub async fn serve(self, io: &mut impl PasswordsTransport) -> Result<(), String> {
        self.serve_inner(io, false).await
    }

    /// Neutral local resource exchange. Only native admission selects the
    /// exact reviewed descriptor. Identity confirmation precedes materialization.
    pub async fn serve_owned_resource(
        self,
        io: &mut impl PasswordsTransport,
    ) -> Result<(), String> {
        self.serve_inner(io, true).await
    }

    async fn serve_inner(
        self,
        io: &mut impl PasswordsTransport,
        neutral: bool,
    ) -> Result<(), String> {
        let (account, local) = {
            let state = self.service.state.lock().await;
            (
                state.local_public_key.clone(),
                self.reader.header(&self.service, &state)?,
            )
        };
        let closed = |_| {
            if neutral {
                "Resource exchange closed"
            } else {
                "Passwords dialogue closed"
            }
        };
        io.check_live().map_err(closed)?;
        if neutral {
            resource_exchange::write_identity(io,&account,&local)?;
            let confirmed=resource_exchange::read_confirmation_checked(io,resource_exchange::REVIEWED_WRITER_EXCHANGE,&account,|original| original.check_live().map_err(closed))?;
            io.check_live().map_err(closed)?;
            if !confirmed{return Ok(());}
            {
                let state=self.service.state.lock().await;
                if state.local_public_key!=account||self.reader.header(&self.service,&state)?!=local{
                    return Err("Resource exchange changed".into());
                }
            }
        } else {
            io.write_all(local.as_bytes()).map_err(closed)?;
        }
        self.serve_confirmed(io).await
    }
    async fn serve_confirmed(mut self,io:&mut impl PasswordsTransport)->Result<(),String>{
        let closed=|_|"Resource exchange closed";
        loop {
            io.check_live().map_err(closed)?;
            match self.reader.read_next(&self.service).await? {
                passwords::NextSnapshot::Complete => break,
                passwords::NextSnapshot::Missing => continue,
                passwords::NextSnapshot::Frame(frame) => {
                    io.check_live().map_err(|_| "Passwords dialogue closed")?;
                    frame
                        .write_to(io)
                        .map_err(|_| "Passwords dialogue closed")?;
                }
            }
        }
        let awaiting = {
            let state = self.service.state.lock().await;
            self.reader.finish(&self.service, &state)?
        };
        io.check_live().map_err(|_| "Passwords dialogue closed")?;
        io.write_all(&0u32.to_be_bytes())
            .map_err(|_| "Passwords dialogue closed")?;
        io.flush().map_err(|_| "Passwords dialogue closed")?;
        // A legacy MyPass sends one bounded frame then awaits ACK without EOF.
        let prepared = awaiting.read_commit(io)?;
        io.check_live().map_err(|_| "Passwords dialogue closed")?;
        // No additional packet can be read after this point. The prepared
        // append is bound to the same writer/review and original owner.
        let ack = match prepared.commit(&self.service).await {
            passwords::CommitOutcome::Applied | passwords::CommitOutcome::Unchanged => 1,
            passwords::CommitOutcome::Rejected(_) => 0,
            passwords::CommitOutcome::Unknown => return Err("Passwords receipt unknown".into()),
        };
        io.check_live().map_err(|_| "Passwords dialogue closed")?;
        io.write_all(&[ack])
            .map_err(|_| "Passwords dialogue closed")?;
        io.flush().map_err(|_| "Passwords dialogue closed")?;
        Ok(())
    }
}
