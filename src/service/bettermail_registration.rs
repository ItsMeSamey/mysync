//! BetterMail registration anti-churn; registration is metadata, NOT a
//! mailbox grant or key. No public typed-registration constructor, no
//! generic RegisterApp mint and no production capability activation.
use super::*;
use centeral_sdk::app_unregister::AppRegistrationBinding;
pub(super) const APP: &str = "app.smallthingz.bettermail";
const NAME: &str = "BetterMail";
const AUTH: &str = "bettermail.auth.v1";
const SYNC: &str = "bettermail.sync.v1";
const CONTROL: &str = "centeral.enrollment-control.v1";
const RECORD: &str = "centeral.owned-record.v1";

fn legacy_protocols() -> Vec<String> {
    vec![AUTH.into(), SYNC.into()]
}
fn typed_protocols() -> Vec<String> {
    vec![AUTH.into(), SYNC.into(), CONTROL.into(), RECORD.into()]
}
fn legacy(record: &AppRecord) -> bool {
    record.id == APP && record.display_name == NAME && record.protocols == legacy_protocols()
}
fn typed(record: &AppRecord) -> bool {
    record.id == APP && record.display_name == NAME && record.protocols == typed_protocols()
}
fn reserved(record: &AppRecord) -> bool {
    record.protocols.iter().any(|p| p == CONTROL || p == RECORD)
}
fn denied() -> String {
    "Original BetterMail registration review unavailable".into()
}

/// Private original local app authority. The future real platform adapter
/// must hold its *actual* selected consent/owner gate through each effect.
/// No production implementation/mint exists yet; the only implementation
/// below is explicit cfg(test) owned provider identity, not a user grant.
/// Never derive this authority from an app label, remote registration, or DTO.
trait RegistrationAuthority: Send + Sync {
    fn gate(&self) -> Arc<std::sync::Mutex<()>>;
    // Called only under original gate and actual service state lock. Must
    // not reacquire service/package locks already held by typed admission.
    // Retirement closes this original gate, then releases before callbacks.
    fn current(&self, service: &CenteralService, state: &ServiceState) -> bool;
}
struct ReviewedRegistration {
    prior: AppRegistrationBinding,
    authority: Arc<dyn RegistrationAuthority>,
}
struct Original {
    binding: AppRegistrationBinding,
    authority: Arc<dyn RegistrationAuthority>,
}
#[derive(Default)]
struct Slot {
    original: Option<Original>,
    blocked: bool,
}
#[derive(Default)]
pub(super) struct Runtime(std::sync::Mutex<Slot>);

pub(super) enum LegacyDisposition {
    Ordinary,
    Preserve(AppRecord),
    Deny,
}

impl Runtime {
    /// Called under existing registration gate + actual state lock. The
    /// previous legacy credential request checks only Response::App; returning
    /// the durable original typed union avoids a write/revision churn, not
    /// a permission grant. Exact caller/owner admission remains mandatory.
    pub(super) fn legacy_disposition(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        requested: &AppRecord,
        raw_protocol_count: usize,
    ) -> LegacyDisposition {
        if requested.id != APP {
            return LegacyDisposition::Ordinary;
        }
        // Generic registration must never create or republish typed content
        // capabilities. Dedicated reviewed method below, not this Handler.
        if reserved(requested) {
            return LegacyDisposition::Deny;
        }
        let mut existing = state.apps.iter().filter(|app| app.id == APP);
        let Some(current) = existing.next() else {
            return LegacyDisposition::Ordinary;
        };
        if existing.next().is_some() {
            return LegacyDisposition::Deny;
        }
        if !reserved(current) {
            // Preserve the established exact credential pair. Broader generic
            // registration cannot silently remove its protocols; a future
            // intentional change has a separate reviewed transaction.
            if legacy(current) && !legacy(requested) {
                return LegacyDisposition::Deny;
            }
            return LegacyDisposition::Ordinary;
        }
        // Partial/unknown typed metadata is never silently overwritten.
        if !typed(current) || !legacy(requested) || raw_protocol_count != 2 {
            return LegacyDisposition::Deny;
        }
        let Ok(slot) = self.0.lock() else {
            return LegacyDisposition::Deny;
        };
        let Some(original) = slot.original.as_ref().filter(|_| !slot.blocked) else {
            return LegacyDisposition::Deny;
        };
        let gate = original.authority.gate();
        let Ok(_admission) = gate.lock() else {
            return LegacyDisposition::Deny;
        };
        if !original.authority.current(service, state)
            || service
                .app_registration_binding(state, APP)
                .ok()
                .flatten()
                .as_ref()
                != Some(&original.binding)
            || original.binding.app != *current
        {
            return LegacyDisposition::Deny;
        }
        LegacyDisposition::Preserve(current.clone())
    }
    // Durable original registration is independent of mailbox/key grant.
    // Uncertain or replaced originals remain fenced, never auto-adopted.
    pub(super) fn current_original(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Option<AppRegistrationBinding> {
        let slot = self.0.lock().ok()?;
        let original = slot.original.as_ref().filter(|_| !slot.blocked)?;
        let gate = original.authority.gate();
        let _admission = gate.lock().ok()?;
        (original.authority.current(service, state)
            && service
                .app_registration_binding(state, APP)
                .ok()
                .flatten()
                .as_ref()
                == Some(&original.binding)
            && typed(&original.binding.app))
        .then(|| original.binding.clone())
    }
}

/// Private native transaction for a future actual app-owned explicit review.
/// The argument is consumed, not Clone or serde; no production caller can
/// construct it today. Existing credential registration and resource are
/// preserved. Explicit remote account replication/peer convergence remains
/// required before any typed live enrollment, not inferred from broadcast.
async fn publish_reviewed(
    service: &CenteralService,
    review: ReviewedRegistration,
) -> Result<AppRegistrationBinding, String> {
    let registration = service.controlled.registration_gate.lock().await;
    let mut state = service.state.lock().await;
    let result = {
        let mut runtime = service
            .bettermail_registration
            .0
            .lock()
            .map_err(|_| denied())?;
        if runtime.blocked || runtime.original.is_some() {
            return Err(denied());
        }
        let gate = review.authority.gate();
        let _admission = gate.lock().map_err(|_| denied())?;
        let exact = service
            .app_registration_binding(&state, APP)
            .map_err(|_| denied())?
            .ok_or_else(denied)?;
        if exact != review.prior
            || !review.authority.current(service, &state)
            || !(legacy(&exact.app) || typed(&exact.app))
        {
            return Err(denied());
        }
        let mut matches = state
            .apps
            .iter()
            .enumerate()
            .filter(|(_, item)| item.id == APP);
        let (index, previous) = matches.next().ok_or_else(denied)?;
        if matches.next().is_some() {
            return Err(denied());
        }
        let previous = previous.clone();
        let mut changed = false;
        if legacy(&exact.app) {
            // Exact original durable credential registration, no generic
            // app alias and no new resource or permission.
            let mut next = previous.clone();
            next.protocols = typed_protocols();
            let mask = AccountStateSyncChangeMask {
                apps: true,
                ..Default::default()
            };
            let mut rollback = AccountRevisionRollback::snapshot(&state, mask);
            state.apps[index] = next;
            if let Err(error) =
                prepare_account_state_revision_scoped(&mut state, &mut rollback, mask)
                    .and_then(|_| service.persist(&state))
            {
                state.apps[index] = previous;
                rollback.restore(&mut state);
                return Err(error);
            }
            changed = true;
        }
        // The rename may already be authoritative; a failed directory barrier
        // is debt, not permission to roll back/retry or attach live owner.
        if let Err(error) = sync_service_state_directory(&service.base_path) {
            runtime.blocked = true;
            return Err(error);
        }
        let Some(binding) = service.app_registration_binding(&state, APP).ok().flatten() else {
            runtime.blocked = true;
            return Err(denied());
        };
        if !typed(&binding.app)
            || !review.authority.current(service, &state)
            || binding.account_public_key != exact.account_public_key
            || binding.provider_instance != exact.provider_instance
        {
            runtime.blocked = true;
            return Err(denied());
        }
        // If the exact recognized union was already replicated, explicit
        // independently reviewed local adoption is metadata-only, no rewrite.
        runtime.original = Some(Original {
            binding: binding.clone(),
            authority: review.authority.clone(),
        });
        (binding, changed)
    };
    drop(state);
    drop(registration);
    if result.1 {
        service.broadcast_current_account_state().await;
    }
    // Broadcast is not a peer receipt, and an awaited send may outlive the
    // local original; never return a replacement or stale local binding.
    let state = service.state.lock().await;
    if service
        .bettermail_registration
        .current_original(service, &state)
        .as_ref()
        != Some(&result.0)
    {
        return Err(denied());
    }
    Ok(result.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::AppRegistration;
    use std::sync::atomic::{AtomicBool, Ordering};
    pub(super) struct FixtureAuthority {
        account: String,
        device: String,
        provider: String,
        open: AtomicBool,
        gate: Arc<std::sync::Mutex<()>>,
    }
    impl RegistrationAuthority for FixtureAuthority {
        fn gate(&self) -> Arc<std::sync::Mutex<()>> {
            self.gate.clone()
        }
        fn current(&self, service: &CenteralService, state: &ServiceState) -> bool {
            self.open.load(Ordering::Acquire)
                && service.local_package_principal.is_none()
                && service.local_package_owner.is_none()
                && !service.local_package_cleanup
                && self.account == state.local_public_key
                && self.device == state.current_device_id
                && self.provider == service.persistent_forward_instance
        }
    }
    pub(super) async fn reviewed_fixture(
        service: &CenteralService,
    ) -> (ReviewedRegistration, Arc<FixtureAuthority>) {
        let state = service.state.lock().await;
        let prior = service
            .app_registration_binding(&state, APP)
            .unwrap()
            .unwrap();
        let authority = Arc::new(FixtureAuthority {
            account: state.local_public_key.clone(),
            device: state.current_device_id.clone(),
            provider: service.persistent_forward_instance.clone(),
            open: AtomicBool::new(true),
            gate: Arc::default(),
        });
        (
            ReviewedRegistration {
                prior,
                authority: authority.clone(),
            },
            authority,
        )
    }
    fn request(protocols: Vec<String>) -> Request {
        Request::RegisterApp(AppRegistration {
            display_name: NAME.into(),
            protocols,
        })
    }
    async fn binding(service: &CenteralService) -> AppRegistrationBinding {
        let state = service.state.lock().await;
        service
            .app_registration_binding(&state, APP)
            .unwrap()
            .unwrap()
    }
    #[tokio::test]
    async fn actual_legacy_refresh_preserves_owned_typed_registration_without_write() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(matches!(
            service.handle(APP, request(legacy_protocols())).await,
            Response::App(_)
        ));
        let legacy_binding = binding(&service).await;
        // Generic registration cannot create the typed metadata union.
        assert!(matches!(
            service.handle(APP, request(typed_protocols())).await,
            Response::Error { .. }
        ));
        assert_eq!(binding(&service).await, legacy_binding);
        let (review, authority) = reviewed_fixture(&service).await;
        let original = publish_reviewed(&service, review).await.unwrap();
        assert!(typed(&original.app));
        assert_ne!(
            original.registration_revision,
            legacy_binding.registration_revision
        );
        let persisted = std::fs::read(state_path(temp.path())).unwrap();
        let metadata = std::fs::metadata(state_path(temp.path())).unwrap();
        for _ in 0..4 {
            assert_eq!(
                service.handle(APP, request(legacy_protocols())).await,
                Response::App(original.app.clone())
            );
        }
        assert_eq!(binding(&service).await, original);
        assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), persisted);
        assert_eq!(
            std::fs::metadata(state_path(temp.path()))
                .unwrap()
                .modified()
                .unwrap(),
            metadata.modified().unwrap()
        );
        let state = service.state.lock().await;
        assert_eq!(
            service
                .bettermail_registration
                .current_original(&service, &state),
            Some(original.clone())
        );
        drop(state);
        let mut duplicate = legacy_protocols();
        duplicate.push(AUTH.into());
        assert!(matches!(
            service.handle(APP, request(duplicate)).await,
            Response::Error { .. }
        ));
        assert!(matches!(
            service
                .handle(APP, request(vec![AUTH.into(), SYNC.into(), CONTROL.into()]))
                .await,
            Response::Error { .. }
        ));
        assert!(matches!(
            service.handle(APP, request(typed_protocols())).await,
            Response::Error { .. }
        ));
        // Retired original cannot grant compatibility, adopt a new owner or
        // rewrite typed metadata through a generic legacy call.
        {
            let _gate = authority.gate.lock().unwrap();
            authority.open.store(false, Ordering::Release);
        }
        assert!(matches!(
            service.handle(APP, request(legacy_protocols())).await,
            Response::Error { .. }
        ));
        assert_eq!(binding(&service).await, original);
        assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), persisted);
        let (replacement, _) = reviewed_fixture(&service).await;
        assert!(publish_reviewed(&service, replacement).await.is_err());
    }
    #[tokio::test]
    async fn actual_unrelated_registration_and_unreviewed_union_remain_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let other = "other.registration.fixture";
        assert!(matches!(
            service
                .handle(
                    other,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Other".into(),
                        protocols: vec!["other.old".into()]
                    })
                )
                .await,
            Response::App(_)
        ));
        let before = {
            let state = service.state.lock().await;
            service
                .app_registration_binding(&state, other)
                .unwrap()
                .unwrap()
        };
        assert!(matches!(
            service
                .handle(
                    other,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Other".into(),
                        protocols: vec!["other.new".into()]
                    })
                )
                .await,
            Response::App(_)
        ));
        let after = {
            let state = service.state.lock().await;
            service
                .app_registration_binding(&state, other)
                .unwrap()
                .unwrap()
        };
        assert_ne!(before.registration_revision, after.registration_revision);
        // Simulate already replicated typed metadata with no local review,
        // or legacy partial shape. It is not a locally authenticated owner.
        assert!(matches!(
            service.handle(APP, request(legacy_protocols())).await,
            Response::App(_)
        ));
        {
            let mut state = service.state.lock().await;
            let index = state.apps.iter().position(|a| a.id == APP).unwrap();
            let mask = AccountStateSyncChangeMask {
                apps: true,
                ..Default::default()
            };
            let mut rollback = AccountRevisionRollback::snapshot(&state, mask);
            state.apps[index].protocols = typed_protocols();
            prepare_account_state_revision_scoped(&mut state, &mut rollback, mask).unwrap();
            service.persist(&state).unwrap();
            sync_service_state_directory(&service.base_path).unwrap();
        }
        let imported = binding(&service).await;
        assert!(matches!(
            service.handle(APP, request(legacy_protocols())).await,
            Response::Error { .. }
        ));
        assert_eq!(binding(&service).await, imported);
        let (review, _) = reviewed_fixture(&service).await;
        // Explicit independent local review can retain the actual already
        // replicated original binding with no revision mutation.
        assert_eq!(publish_reviewed(&service, review).await.unwrap(), imported);
        assert_eq!(
            service.handle(APP, request(legacy_protocols())).await,
            Response::App(imported.app)
        );
    }
    #[tokio::test]
    async fn actual_partial_typed_metadata_and_credential_pruning_are_denied() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(matches!(
            service.handle(APP, request(legacy_protocols())).await,
            Response::App(_)
        ));
        let legacy_binding = binding(&service).await;
        assert!(matches!(
            service
                .handle(APP, request(vec!["other.protocol".into()]))
                .await,
            Response::Error { .. }
        ));
        assert_eq!(binding(&service).await, legacy_binding);
        {
            let mut state = service.state.lock().await;
            let index = state.apps.iter().position(|a| a.id == APP).unwrap();
            let mask = AccountStateSyncChangeMask {
                apps: true,
                ..Default::default()
            };
            let mut rollback = AccountRevisionRollback::snapshot(&state, mask);
            // Represents actual durable replicated/legacy partial metadata,
            // not a local generic RegisterApp creation permission.
            state.apps[index].protocols = vec![AUTH.into(), SYNC.into(), CONTROL.into()];
            prepare_account_state_revision_scoped(&mut state, &mut rollback, mask).unwrap();
            service.persist(&state).unwrap();
            sync_service_state_directory(&service.base_path).unwrap();
        }
        let partial = binding(&service).await;
        let before = std::fs::read(state_path(temp.path())).unwrap();
        assert!(matches!(
            service.handle(APP, request(legacy_protocols())).await,
            Response::Error { .. }
        ));
        let (review, _) = reviewed_fixture(&service).await;
        assert!(publish_reviewed(&service, review).await.is_err());
        assert_eq!(binding(&service).await, partial);
        assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), before);
    }
}

#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
mod paired;
