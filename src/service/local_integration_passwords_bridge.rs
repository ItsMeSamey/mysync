//! Trusted in-process, typed MyPass legacy dialogue. No caller-supplied
//! resource/route/revision, no generic Provider Request.
use super::*;
use std::io::{Read, Write};

/// Private same-process transport; check_live revalidates original Android
/// caller, provider and deadline. No caller-provided endpoint enters native.
pub trait PasswordsTransport: Read + Write {
    fn check_live(&mut self) -> std::io::Result<()>;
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
    pub async fn serve(mut self, io: &mut impl PasswordsTransport) -> Result<(), String> {
        let local = {
            let state = self.service.state.lock().await;
            self.reader.header(&self.service, &state)?
        };
        io.check_live().map_err(|_| "Passwords dialogue closed")?;
        io.write_all(local.as_bytes())
            .map_err(|_| "Passwords dialogue closed")?;
        loop {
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
