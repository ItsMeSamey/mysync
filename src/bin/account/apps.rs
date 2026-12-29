// SPDX-License-Identifier: GPL-3.0-only
//! Local UI only. Resolve each review to the exact provider and registration revision.
use super::removal_store::{Intent, RetirementEvidence, Store};
use super::{CHANGED, Client, Digest, OFFLINE, Result, Sha256};
use centeral_sdk::app_unregister::{
    AppRegistrationBinding, AppUnregisterClosureBasis, AppUnregisterOperationRecord,
    AppUnregisterOutcome,
};
use std::path::PathBuf;

pub(super) async fn registered(
    owner: &Client,
    account: &str,
    app: &centeral_sdk::protocol::AppRecord,
) -> Result<(Client, AppRegistrationBinding, String)> {
    let peer = Client::connect(&app.id)
        .await
        .map_err(|_| OFFLINE)?
        .pin_provider_generation()
        .await
        .map_err(|_| OFFLINE)?;
    if !peer.shares_pinned_provider_generation(owner) {
        return Err(CHANGED);
    }
    let binding = peer
        .app_registration_binding()
        .await
        .map_err(|_| CHANGED)?
        .ok_or(CHANGED)?;
    if binding.account_public_key != account || &binding.app != app {
        return Err(CHANGED);
    }
    let digest = hex::encode(Sha256::digest(
        serde_json::to_vec(&binding).map_err(|_| CHANGED)?,
    ));
    Ok((peer, binding, digest))
}

async fn disk<T: Send + 'static>(
    f: impl FnOnce() -> std::result::Result<T, String> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| CHANGED)?
        .map_err(|_| "Could not save app removal. Refresh and try again.")
}

pub(super) async fn remove(
    config: PathBuf,
    peer: Client,
    reviewed: AppRegistrationBinding,
) -> Result<()> {
    let saved = reviewed.clone();
    let (store, intent, fresh) = disk(move || {
        let store = Store::open(
            config,
            saved.account_public_key.clone(),
            saved.app.id.clone(),
        )?;
        store.reconcile()?;
        if let Some(original) = store.pending()? {
            return Ok((store, original, false));
        }
        let allocated = store.allocate(saved)?;
        let intent = store.mark_dispatch_requested(&allocated.operation_id)?;
        Ok((store, intent, true))
    })
    .await?;
    let op = intent.operation_id.clone();
    let account = &intent.binding.account_public_key;
    // Recover an interrupted command without ever applying it to a new registration.
    let receipt = if fresh {
        peer.unregister_app_idempotent(op.clone(), intent.binding.clone())
            .await
            .map_err(|_| CHANGED)?
    } else if let Some(record) = intent
        .terminal
        .clone()
        .filter(|record| receipt_closes_original(&intent, record))
    {
        record
    } else if let Some(record) = peer
        .app_unregister_operation(op.clone(), account)
        .await
        .map_err(|_| CHANGED)?
    {
        record
    } else {
        peer.cancel_app_unregister_operation(op.clone(), intent.binding.clone())
            .await
            .map_err(|_| CHANGED)?
    };
    if !receipt_closes_original(&intent, &receipt) {
        return Err(CHANGED);
    }
    let applied =
        receipt.expected == reviewed && matches!(receipt.outcome, AppUnregisterOutcome::Applied);
    let store = disk(move || {
        let noted = store.record_terminal(receipt)?;
        store.mark_retirement_requested(&noted.operation_id)?;
        Ok(store)
    })
    .await?;
    peer.retire_app_unregister_through(&op.namespace, op.sequence, account)
        .await
        .map_err(|_| CHANGED)?;
    disk(move || store.finish_retired(&op, RetirementEvidence::Acknowledged)).await?;
    if !applied {
        return Err(CHANGED);
    }
    Ok(())
}
fn receipt_closes_original(intent: &Intent, receipt: &AppUnregisterOperationRecord) -> bool {
    if receipt.operation_id != intent.operation_id || receipt.expected != intent.binding {
        return false;
    }
    if receipt.decision_provider_instance == intent.binding.provider_instance {
        return true;
    }
    if !intent.dispatch_requested && matches!(receipt.outcome, AppUnregisterOutcome::Cancelled) {
        return true;
    }
    matches!(&receipt.closure_basis, Some(AppUnregisterClosureBasis::JoinedOriginalProvider { provider_instance, retirement_id })
        if provider_instance == &intent.binding.provider_instance && *retirement_id != 0
            && matches!(receipt.outcome, AppUnregisterOutcome::Cancelled | AppUnregisterOutcome::Rejected { .. }))
}
