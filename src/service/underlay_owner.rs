//! Retains the original Provider runtime and DNS discovery through startup and retirement.
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{
    CenteralService, runtime_retirement, underlay::actor::ProviderUnderlay,
    underlay::provider_driver::ConcreteDriverFactory, vpn_authority::ServiceVpnAuthority,
};

pub(super) struct ProviderUnderlayOwner {
    pub(super) actor: Arc<ProviderUnderlay>,
    factory: Arc<ConcreteDriverFactory>,
    // This is the same Swarm whose handle the factory protects.
    _swarm: Arc<crate::net::Swarm>,
}
impl ProviderUnderlayOwner {
    pub(super) fn dns_service_status(&self) -> centeral_sdk::underlay::VpnDnsServiceStatus {
        let identity = self.actor.identity();
        let (policy_revision, selection) = self.factory.dns_service_status();
        let (capability, unavailable) = match selection {
            Ok(capability) => (Some(capability), None),
            Err(reason) => (None, Some(reason)),
        };
        centeral_sdk::underlay::VpnDnsServiceStatus {
            provider_instance_id: identity.provider_instance_id,
            provider_generation: identity.provider_generation,
            policy_revision,
            capability,
            unavailable,
        }
    }

    pub(super) async fn shutdown(&self) -> Result<(), String> {
        self.actor.shutdown().await.map_err(str::to_owned)?;
        if !self
            .factory
            .shutdown_monitor()
            .await
            .map_err(|error| error.to_string())?
        {
            return Err("Provider DNS discovery cleanup remains pending".into());
        }
        Ok(())
    }
}

#[derive(Default)]
struct StartupResources {
    factory: Option<Arc<ConcreteDriverFactory>>,
    owner: Option<Arc<ProviderUnderlayOwner>>,
    endpoint_retention: Option<centeral_sdk::EndpointRetention>,
}

/// The guard exists before discovery starts; cancellation never drops the last
/// owner of a monitor, an actor, or its original network runtime.
pub(super) async fn initialize(
    service: &mut CenteralService,
    endpoint: &Path,
    endpoint_retention: centeral_sdk::EndpointRetention,
    startup: Option<runtime_retirement::StartupGuard>,
    pre_cleanup: Option<runtime_retirement::Cleanup>,
) -> Result<Option<runtime_retirement::StartupGuard>, String> {
    let Some(swarm) = service.network.clone() else {
        return Ok(startup);
    };
    if service.underlay.is_some() {
        return Err("Provider underlay already initialized".into());
    }
    let account_id = service.state.lock().await.local_public_key.clone();
    super::validate_public_key(&account_id)
        .map_err(|_| "Provider account identity is unavailable".to_owned())?;
    let uid = rustix::process::getuid().as_raw();
    let pid = std::process::id();
    if uid == 0 || rustix::process::geteuid().as_raw() != uid || pid == 0 {
        return Err("Provider underlay requires an ordinary OS-user process".into());
    }
    let parent = endpoint
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or("Provider underlay requires an absolute IPC parent directory")?
        .join("underlay");
    let mut random = [0u8; 32];
    getrandom::fill(&mut random).map_err(|_| "Provider underlay identity generation failed")?;
    let instance = hex::encode(random);
    let slots = Arc::new(Mutex::new(StartupResources {
        endpoint_retention: Some(endpoint_retention),
        ..StartupResources::default()
    }));
    let cleanup_slots = slots.clone();
    let retained_swarm = swarm.clone();
    let cleanup: runtime_retirement::Cleanup = Arc::new(move || {
        let (owner, factory) = {
            let slots = cleanup_slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (slots.owner.clone(), slots.factory.clone())
        };
        let swarm = retained_swarm.clone();
        let retention_slots = cleanup_slots.clone();
        let pre_cleanup = pre_cleanup.clone();
        Box::pin(async move {
            let result = if let Some(owner) = owner {
                owner.shutdown().await
            } else if let Some(factory) = factory {
                match factory.shutdown_monitor().await {
                    Ok(true) => Ok(()),
                    Ok(false) => Err("Provider DNS startup cleanup remains pending".into()),
                    Err(error) => Err(error.to_string()),
                }
            } else {
                Ok(())
            };
            drop(swarm);
            result?;
            if let Some(pre_cleanup) = pre_cleanup {
                pre_cleanup().await?;
            }
            // Actor/monitor AND original pre-runtime storage owner retired.
            // A failed cleanup preserves the same lock in its debt owner.
            drop(retention_slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .endpoint_retention.take());
            Ok(())
        })
    });
    let guard = if let Some(mut guard) = startup {
        // Compose into the existing one startup owner before acquiring any
        // underlay resources. Do not create a second retirement authority.
        guard.replace_cleanup(cleanup)?;
        guard
    } else {
        runtime_retirement::StartupGuard::new(cleanup)?
    };
    let factory = Arc::new(
        ConcreteDriverFactory::connect(
            swarm.underlay_runtime().handle(),
            parent,
            uid,
            Duration::from_secs(10),
        )
        .await
        .map_err(|error| error.to_string())?,
    );
    // connect returns immediately after storing its monitor; no fallible work
    // or await may occur before this retained cleanup slot acquires the factory.
    slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .factory = Some(factory.clone());
    let authority = ServiceVpnAuthority::new(
        service.state.clone(),
        swarm.clone(),
        service.peer_accounts.clone(),
    );
    let actor = Arc::new(
        ProviderUnderlay::new(
            instance,
            1,
            account_id,
            uid,
            pid,
            authority.clone(),
            factory.clone(),
        )
        .map_err(str::to_owned)?,
    );
    let owner = Arc::new(ProviderUnderlayOwner {
        actor: actor.clone(),
        factory,
        _swarm: swarm,
    });
    slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .owner = Some(owner.clone());
    authority.bind_owner(&actor).map_err(str::to_owned)?;
    service.vpn_authority = Some(authority);
    service.underlay = Some(owner);
    Ok(Some(guard))
}

pub(super) fn retirement_barrier(owner: Arc<ProviderUnderlayOwner>) -> runtime_retirement::Cleanup {
    Arc::new(move || {
        let owner = owner.clone();
        Box::pin(async move { owner.shutdown().await })
    })
}
