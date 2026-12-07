//! Typed one-prefix Consumer control inside the original mesh command ledger.
use super::{Command, Owner, Result, ReviewCapability, json, positive_long};
use centeral::service::{
    DeviceSubnetConfirmationRecovery, DeviceSubnetConnectionHandle,
    DeviceSubnetConnectionPhase as Phase, DeviceSubnetConnectionReview,
    DeviceSubnetPacketAddressReview, DeviceSubnetReview, DeviceSubnetSetupPhase,
    DeviceSubnetSetupReview,
};
use serde_json::Value;

pub(super) enum Review {
    Setup(DeviceSubnetSetupReview),
    Addresses {
        device: String,
        capability: DeviceSubnetPacketAddressReview,
    },
    Prefix(DeviceSubnetReview),
    Connect(DeviceSubnetConnectionReview),
}
impl Review {
    fn kind(&self) -> &'static str {
        match self {
            Self::Setup(_) => "subnet_setup",
            Self::Addresses { .. } => "subnet_addresses",
            Self::Prefix(_) => "subnet_prefix",
            Self::Connect(_) => "subnet_connect",
        }
    }
}
#[derive(Clone)]
pub(super) struct Connection {
    token: String,
    review: DeviceSubnetConnectionReview,
}
fn connection(owner: &Owner, token: &str) -> Result<Connection> {
    owner
        .subnet
        .lock()
        .map_err(|_| "Original subnet registry poisoned")?
        .as_ref()
        .filter(|saved| saved.token == token)
        .cloned()
        .ok_or_else(|| "Original subnet connection changed".into())
}
pub(super) fn original(owner: &Owner, token: &str) -> Result<DeviceSubnetConnectionHandle> {
    connection(owner, token)?
        .review
        .original_operation()
        .ok_or_else(|| "Original confirmation requires recovery".into())
}
fn summary(saved: &Connection) -> Result<Value> {
    let d = saved.review.description();
    let handle = saved.review.original_operation();
    if !positive_long(d.grant_revision)
        || !positive_long(d.publication_revision)
        || !positive_long(d.expires_at_ms)
        || handle
            .as_ref()
            .is_some_and(|handle| !positive_long(handle.operation().sequence))
    {
        return Err("Original subnet connection exceeds Android counter range".into());
    }
    let status = handle
        .as_ref()
        .map(|handle| handle.snapshot())
        .transpose()?;
    let phase = status
        .as_ref()
        .map(|status| match status.phase {
            Phase::WaitingSession => "waiting_session",
            Phase::Negotiating => "negotiating",
            Phase::AwaitingConsent => "awaiting_consent",
            Phase::EnabledReceipt => "enabled_receipt",
            Phase::Stopping => "stopping",
            Phase::Closed => "closed",
            Phase::CleanupPending => "cleanup_pending",
            Phase::PreparingNative => "negotiating",
            Phase::NegotiatedNoNative => "cleanup_pending",
        })
        .unwrap_or("cleanup_pending");
    Ok(
        json!({"connection":saved.token,"operation":handle.as_ref().map(|handle|handle.operation()),
        "phase":phase,"session":status.as_ref().and_then(|status|status.session.clone()),
        "device":d.remote_device,"prefix":format!("{}/{}",d.prefix.network(),d.prefix.length()),"grant_revision":d.grant_revision,
        "publication_revision":d.publication_revision,"expires_at_ms":d.expires_at_ms,
        "operation_error":status.as_ref().and_then(|status|status.operation_error.clone()),
        "cleanup_error":status.as_ref().and_then(|status|status.cleanup_error.clone()),
        "whole_joined":status.as_ref().is_some_and(|status|status.whole_joined),
        "confirmation_uncertain":handle.is_none(),"native_ready":false}),
    )
}
async fn publish_review(owner: &Owner, capability: Review, mut value: Value) -> Result<Value> {
    let mut saved = owner.review.lock().await;
    if saved.is_some() {
        return Err("Cancel or confirm the original review first".into());
    }
    if !owner.active() {
        return Err("Original Consumer admission closed during review".into());
    }
    let token = hex::encode(rand::random::<[u8; 16]>());
    value["review"] = json!(token);
    value["kind"] = json!(capability.kind());
    value["native_ready"] = json!(false);
    *saved = Some(super::Review {
        token,
        capability: ReviewCapability::Subnet(capability),
    });
    Ok(value)
}
async fn consume(owner: &Owner, token: &str, kind: &str) -> Result<Review> {
    if !owner.active() {
        return Err("Original Consumer admission closed before confirmation".into());
    }
    let mut slot = owner.review.lock().await;
    let saved = slot
        .as_ref()
        .ok_or("Original subnet review absent or consumed")?;
    let ReviewCapability::Subnet(review) = &saved.capability else {
        return Err("Original review is not a subnet review".into());
    };
    if saved.token != token || review.kind() != kind {
        return Err("Original subnet review differs".into());
    }
    let ReviewCapability::Subnet(review) = slot
        .take()
        .ok_or("Original subnet review disappeared")?
        .capability
    else {
        return Err("Original subnet review changed".into());
    };
    owner
        .cleanup_complete
        .store(false, std::sync::atomic::Ordering::Release);
    Ok(review)
}
async fn quiet(owner: &Owner, device: &str) -> Result<()> {
    super::packets::ensure_available(owner)?;
    if owner
        .subnet
        .lock()
        .map_err(|_| "Original subnet registry poisoned")?
        .as_ref()
        .is_some_and(|saved| {
            saved
                .review
                .original_operation()
                .is_none_or(|handle| !handle.snapshot().is_ok_and(|s| s.whole_joined))
        })
    {
        return Err("Stop and finish the original subnet connection first".into());
    }
    if !owner
        .controller
        .snapshot(device)
        .await?
        .active_devices
        .is_empty()
    {
        return Err("Disconnect existing device connections before using one subnet".into());
    }
    Ok(())
}
fn addresses(value: &centeral::service::DeviceSubnetPacketAddresses) -> Result<Value> {
    if !positive_long(value.book_revision) {
        return Err("Address book exceeds Android counter range".into());
    }
    Ok(
        json!({"local_address":value.local.to_string(),"peer_address":value.peer.to_string(),
        "book_revision":value.book_revision,"changed":value.changed,"native_ready":false}),
    )
}
async fn status(owner: &Owner, device: &str) -> Result<Value> {
    let setup = owner.controller.subnet_setup_snapshot().await?;
    if setup
        .checkpoint_revision
        .is_some_and(|revision| !positive_long(revision))
    {
        return Err("Subnet checkpoint exceeds Android counter range".into());
    }
    let phase = match setup.phase {
        DeviceSubnetSetupPhase::Unavailable => "unavailable",
        DeviceSubnetSetupPhase::NotConfigured => "not_configured",
        DeviceSubnetSetupPhase::Configured => "configured",
        DeviceSubnetSetupPhase::RecoveryRequired => "recovery_required",
    };
    let mut value = json!({"device":device,"setup_phase":phase,"error":setup.error,
        "checkpoint_revision":setup.checkpoint_revision,"addresses":null,"addresses_error":null,
        "advertisements":[],"grants":[],"connection":null,"transit":"unsupported","native_ready":false});
    let saved = owner
        .subnet
        .lock()
        .map_err(|_| "Original subnet registry poisoned")?
        .clone();
    if let Some(saved) = saved {
        value["connection"] = summary(&saved)?;
    }
    if phase != "configured" {
        return Ok(value);
    }
    let policy = owner.controller.subnet_status().await?;
    if !positive_long(policy.checkpoint_revision) {
        return Err("Subnet checkpoint exceeds Android counter range".into());
    }
    value["checkpoint_revision"] = json!(policy.checkpoint_revision);
    let mut advertised = Vec::new();
    for observed in policy
        .advertisements
        .iter()
        .filter(|observed| observed.router == device)
    {
        let p = &observed.publication;
        if !positive_long(p.revision) || !positive_long(p.expires_at_ms) {
            return Err("Publication exceeds Android counter range".into());
        }
        advertised.push(json!({"revision":p.revision,"prefixes":p.prefixes.iter().map(|p|format!("{}/{}",p.network(),p.length())).collect::<Vec<_>>(),
            "expires_at_ms":p.expires_at_ms,"withdrawn":p.withdrawn}));
    }
    value["advertisements"] = json!(advertised);
    let mut grants = Vec::new();
    for grant in policy.grants.iter().filter(|grant| grant.router == device) {
        if !positive_long(grant.revision) || !positive_long(grant.expires_at_ms) {
            return Err("Grant exceeds Android counter range".into());
        }
        grants.push(json!({"revision":grant.revision,"prefix":format!("{}/{}",grant.prefix.network(),grant.prefix.length()),"expires_at_ms":grant.expires_at_ms,"revoked":grant.revoked}));
    }
    value["grants"] = json!(grants);
    match owner
        .controller
        .review_subnet_packet_addresses(device)
        .await
    {
        Ok(review) => value["addresses"] = addresses(review.addresses())?,
        Err(error) => value["addresses_error"] = json!(error),
    }
    Ok(value)
}
pub(super) async fn perform(owner: &Owner, command: Command) -> Result<Value> {
    if !matches!(
        command,
        Command::SubnetStatus { .. } | Command::SubnetStop { .. }
    ) && !owner.active()
    {
        return Err("Original Consumer admission closed".into());
    }
    match command {
        Command::SubnetStatus { device } => status(owner, &device).await,
        Command::SubnetReviewSetup { device } => {
            quiet(owner, &device).await?;
            let review = owner.controller.review_subnet_setup(&device).await?;
            let value = json!({"device":device,"creates_registration":review.creates_registration()?,
                "initializes_mesh_store":review.initializes_mesh_store()?});
            publish_review(owner, Review::Setup(review), value).await
        }
        Command::SubnetConfirmSetup { review } => {
            let Review::Setup(review) = consume(owner, &review, "subnet_setup").await? else {
                return Err("Wrong subnet review".into());
            };
            owner.controller.enable_subnet_setup(review).await?;
            Ok(json!({"configured":true,"native_ready":false}))
        }
        Command::SubnetReviewAddresses { device } => {
            quiet(owner, &device).await?;
            let review = owner
                .controller
                .review_subnet_packet_addresses(&device)
                .await?;
            let mut value = addresses(review.addresses())?;
            value["device"] = json!(device);
            publish_review(
                owner,
                Review::Addresses {
                    device,
                    capability: review,
                },
                value,
            )
            .await
        }
        Command::SubnetConfirmAddresses { review } => {
            let Review::Addresses { device, capability } =
                consume(owner, &review, "subnet_addresses").await?
            else {
                return Err("Wrong subnet review".into());
            };
            quiet(owner, &device).await?;
            owner
                .controller
                .initialize_subnet_packet_addresses(capability)
                .await
                .and_then(|a| addresses(&a))
        }
        Command::SubnetReviewPrefix { device, prefix } => {
            quiet(owner, &device).await?;
            let review = owner
                .controller
                .review_subnet_prefix(&device, prefix)
                .await?;
            if !positive_long(review.advertisement_revision()?)
                || !positive_long(review.expires_at_ms()?)
            {
                return Err("Prefix review exceeds Android counter range".into());
            }
            let prefix = review.prefix()?;
            let value = json!({"device":device,"prefix":format!("{}/{}",prefix.network(),prefix.length()),
                "publication_revision":review.advertisement_revision()?,"expires_at_ms":review.expires_at_ms()?});
            publish_review(owner, Review::Prefix(review), value).await
        }
        Command::SubnetConfirmPrefix { review } => {
            let Review::Prefix(review) = consume(owner, &review, "subnet_prefix").await? else {
                return Err("Wrong subnet review".into());
            };
            let saved = owner.controller.approve_subnet_prefix(review).await?;
            if !positive_long(saved.checkpoint_revision)
                || saved
                    .grant_revision
                    .is_some_and(|revision| !positive_long(revision))
            {
                return Err("Saved subnet allowance exceeds Android counter range; original save requires recovery".into());
            }
            Ok(
                json!({"checkpoint_revision":saved.checkpoint_revision,"grant_revision":saved.grant_revision,
                "original_observation_live":saved.original_observation_live,"native_ready":false}),
            )
        }
        Command::SubnetSelect {
            device,
            grant_revision,
            checkpoint_revision,
        } => {
            quiet(owner, &device).await?;
            // Do not implicitly clear another selected peer's scope.
            let policy = owner.controller.subnet_status().await?;
            let selected = policy
                .grants
                .iter()
                .find(|g| g.router == device && g.revision == grant_revision && !g.revoked)
                .ok_or("Exact granted subnet is absent")?;
            if policy
                .selected
                .iter()
                .any(|prefix| *prefix != selected.prefix)
            {
                return Err(
                    "Clear the previous subnet selection before selecting another prefix".into(),
                );
            }
            owner
                .controller
                .select_subnet_grants(&device, &[grant_revision], checkpoint_revision)
                .await?;
            Ok(json!({"selected":true,"native_ready":false}))
        }
        Command::SubnetReviewConnect {
            device,
            grant_revision,
        } => {
            quiet(owner, &device).await?;
            let review = owner
                .controller
                .review_subnet_connection(&device, grant_revision)
                .await?;
            let d = review.description();
            if owner.controller.subnet_status().await?.selected.as_slice() != [d.prefix]
                || !d.consumer
                || !positive_long(d.grant_revision)
                || !positive_long(d.publication_revision)
                || !positive_long(d.expires_at_ms)
            {
                return Err("Choose exactly one current Consumer prefix".into());
            }
            let value = json!({"device":d.remote_device,"account":d.account,"local_device":d.local_device,
                "provider_instance":d.provider_instance,"prefix":format!("{}/{}",d.prefix.network(),d.prefix.length()),"grant_revision":d.grant_revision,
                "publication_revision":d.publication_revision,"expires_at_ms":d.expires_at_ms,
                "creates_packet_registration":d.creates_packet_registration});
            publish_review(owner, Review::Connect(review), value).await
        }
        Command::SubnetConfirmConnect { review } => {
            let Review::Connect(review) = consume(owner, &review, "subnet_connect").await? else {
                return Err("Wrong subnet review".into());
            };
            quiet(owner, &review.description().remote_device).await?;
            let saved = Connection {
                token: hex::encode(rand::random::<[u8; 16]>()),
                review: review.clone(),
            };
            *owner
                .subnet
                .lock()
                .map_err(|_| "Original subnet registry poisoned")? = Some(saved.clone());
            owner
                .controller
                .confirm_platform_subnet_consumer(review)
                .await?;
            summary(&saved)
        }
        Command::SubnetPacketOpen { connection } => {
            super::packets::open_subnet(owner, &connection).await
        }
        Command::SubnetStop { connection: token } => {
            let saved = connection(owner, &token)?;
            saved.review.request_stop();
            let handle = match owner
                .controller
                .recover_subnet_confirmation(&saved.review)
                .await?
            {
                DeviceSubnetConfirmationRecovery::Original(handle) => Some(handle),
                DeviceSubnetConfirmationRecovery::NotEntered { .. } => None,
            };
            let result = if let Some(handle) = handle {
                Some(handle.join().await?)
            } else {
                None
            };
            let whole = result.as_ref().is_none_or(|outcome| outcome.whole_joined);
            if whole {
                owner.controller.clear_subnet_selection().await?;
                let mut slot = owner
                    .subnet
                    .lock()
                    .map_err(|_| "Original subnet registry poisoned")?;
                if slot.as_ref().is_some_and(|current| current.token == token) {
                    slot.take();
                }
            }
            Ok(json!({"connection":token,"whole_joined":whole,
                "operation_error":result.as_ref().and_then(|o|o.operation_error.clone()),
                "cleanup_error":result.as_ref().and_then(|o|o.cleanup_error.clone()),"native_ready":false}))
        }
        _ => Err("Not a subnet command".into()),
    }
}
/// The Kotlin original slot has joined its writer and closed all OS resources.
/// Also covers a packet-open reply lost before the lease was delivered to Kotlin.
pub(super) async fn writer_joined(owner: &Owner) -> Result<()> {
    let saved = owner
        .subnet
        .lock()
        .map_err(|_| "Original subnet registry poisoned")?
        .clone();
    if let Some(saved) = saved
        && let Some(handle) = saved.review.original_operation()
    {
        handle.platform_writer_joined().await?;
    }
    Ok(())
}

// StopAll must finish its command with debt rather than await a counted packet
// whose writer-joined receipt will arrive through the original Kotlin cleanup.
pub(super) async fn prepare_stop(owner: &Owner) -> Result<()> {
    let saved = owner
        .subnet
        .lock()
        .map_err(|_| "Original subnet registry poisoned")?
        .clone();
    if let Some(saved) = saved {
        saved.review.request_stop();
        if let Some(handle) = saved.review.original_operation() {
            handle.prepare_platform_consumer_stop().await?;
        }
    }
    Ok(())
}
