//! State-owned native execution session. One authenticated connection multiplexes
//! this controller's attachments and remains alive between completed runs.
//! Original work cancellation aborts that connection; no reconnect or ordinary
//! request fallback occurs after Attach/Begin on the affected attempt.
use super::{Context, SyncSet};
use centeral::service::ManagedSyncController;
use centeral_sdk::folder_run::{
    FolderRunBundle, FolderRunCompletion, NativeFolderActionPublisher, NativeFolderBinding,
};
use centeral_sdk::managed_sync::ManagedSyncMode;
use centeral_sdk::native_folder_session::{NativeFolderSession, NativeFolderSessionAbort};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub(super) struct Owners(Arc<Mutex<Inventory>>);
#[derive(Default)]
struct Inventory {
    context: Option<Context>,
    controller: Option<ManagedSyncController>,
    sequence: u64,
    session: Option<Session>,
    // Do not silently reopen a failed session under the same controller.
    failed: bool,
    rows: Vec<(SyncSet, NativeFolderBinding)>,
}
#[derive(Clone)]
pub(super) struct Session {
    pub(super) transport: Arc<tokio::sync::Mutex<NativeFolderSession>>,
    abort: NativeFolderSessionAbort,
    active: Arc<std::sync::atomic::AtomicUsize>,
}
impl std::fmt::Debug for Owners {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeFolderOwners").finish_non_exhaustive()
    }
}
impl Inventory {
    fn disconnect(&mut self) {
        if let Some(session) = self.session.take() {
            session.abort.abort();
        }
        self.rows.clear();
    }
}
impl Drop for Inventory {
    fn drop(&mut self) {
        self.disconnect();
    }
}
impl Owners {
    pub(super) fn bind(&self, context: Option<Context>, controller: Option<ManagedSyncController>) {
        let Ok(mut inventory) = self.0.lock() else {
            return;
        };
        if inventory.context != context {
            inventory.disconnect();
            inventory.failed = false;
        }
        inventory.context = context;
        inventory.controller = controller;
    }
    pub(super) fn retire(&self) {
        self.bind(None, None);
    }
    /// A genuinely later original operation may establish a fresh execution
    /// interval. This never retries a request or clears the Provider's unknown latch.
    pub(super) fn new_operation(&self) {
        if let Ok(mut inventory) = self.0.lock()
            && inventory.session.as_ref().is_some_and(|session| {
                session.abort.is_closed()
                    && session.active.load(std::sync::atomic::Ordering::Acquire) == 0
            })
        {
            inventory.disconnect();
            inventory.failed = false;
        }
    }
    pub(super) fn invalidate(&self, _: Option<&[SyncSet]>) {
        let Ok(mut inventory) = self.0.lock() else {
            return;
        };
        // A real attachment mutation ends this multiplexed controller interval.
        // This is transport retirement, never a claim that in-flight work joined.
        inventory.disconnect();
        inventory.failed = false;
    }
    pub(super) fn reconcile(&self, context: Option<&Context>, sets: Option<&[SyncSet]>) {
        let Ok(mut inventory) = self.0.lock() else {
            return;
        };
        let valid = inventory.context.as_ref() == context
            && inventory.rows.iter().all(|(expected, _)| {
                sets.is_some_and(|sets| {
                    sets.iter().filter(|set| set.id == expected.id).count() == 1
                        && sets.iter().any(|set| {
                            expected.same_attachment_configuration(set)
                                && expected.resource_creation_pending
                                    == set.resource_creation_pending
                        })
                })
            });
        if !valid {
            inventory.disconnect();
        }
    }
    pub(super) fn controller(&self, context: &Context) -> Option<ManagedSyncController> {
        let inventory = self.0.lock().ok()?;
        (inventory.context.as_ref() == Some(context))
            .then(|| inventory.controller.clone())
            .flatten()
    }
    pub(super) fn session(
        &self,
        context: &Context,
        set: &SyncSet,
    ) -> Option<(Session, NativeFolderBinding)> {
        let binding = self.binding(context, set)?;
        let inventory = self.0.lock().ok()?;
        let session = inventory.session.as_ref()?;
        (!session.abort.is_closed()).then(|| (session.clone(), binding))
    }
    pub(super) fn binding(&self, context: &Context, set: &SyncSet) -> Option<NativeFolderBinding> {
        let (binding, abort) = self.retained_binding(context, set)?;
        (!abort.is_closed()).then_some(binding)
    }
    /// Identifies the original enrollment even if the query just lost its transport.
    pub(super) fn retained_binding(
        &self,
        context: &Context,
        set: &SyncSet,
    ) -> Option<(NativeFolderBinding, NativeFolderSessionAbort)> {
        let inventory = self.0.lock().ok()?;
        if inventory.context.as_ref() != Some(context) || inventory.failed {
            return None;
        }
        let mut rows = inventory.rows.iter().filter(|(expected, _)| {
            expected.same_attachment_configuration(set)
                && expected.resource_creation_pending == set.resource_creation_pending
        });
        let binding = rows.next()?.1.clone();
        let abort = inventory.session.as_ref()?.abort.clone();
        rows.next().is_none().then_some((binding, abort))
    }
    /// Only the original serial Files task calls this. Pre-session observation
    /// unavailability leaves legacy sync possible; once attached, errors return
    /// to that attempt and cannot replay its I/O through an ordinary Client.
    pub(super) async fn begin(
        &self,
        context: &Context,
        set: &SyncSet,
        app_id: &str,
    ) -> centeralsync_core::Result<Option<SessionRun>> {
        let Some(controller) = self.controller(context) else {
            return Ok(None);
        };
        let client = centeral_sdk::Client::from_pinned_endpoint(app_id, context.endpoint.clone())
            .map_err(centeralsync_core::Error::from)?;
        let capability = client
            .native_folder_capability()
            .await
            .map_err(centeralsync_core::Error::from)?;
        let capability = match capability {
            centeral_sdk::native_folder_session::NativeFolderCapability::Available(context) => {
                context
            }
            centeral_sdk::native_folder_session::NativeFolderCapability::ReportingUnavailable(
                _,
            ) => return Ok(None),
        };
        let Some((account, instance)) = controller.native_folder_provider_identity().await else {
            return Err(unavailable());
        };
        if account != context.account_id
            || set.account_id.as_deref() != Some(account.as_str())
            || !set.enabled
            || capability.account_public_key != account
            || capability.provider_instance != instance
        {
            return Err(unavailable());
        }
        if client
            .identity()
            .await
            .map_err(centeralsync_core::Error::from)?
            .0
            != account
        {
            return Err(unavailable());
        }
        let resources = client
            .list_resources()
            .await
            .map_err(centeralsync_core::Error::from)?;
        let resources = resources
            .into_iter()
            .filter(|record| {
                record.key.app_id == app_id
                    && ["files", "manifest", "entries"]
                        .iter()
                        .any(|role| record.key.resource_id == format!("sync/{}/{role}", set.id))
            })
            .collect::<Vec<_>>();
        let Some(bundle) = FolderRunBundle::from_resources(app_id, &set.id, &resources) else {
            return Err(unavailable());
        };
        if controller.native_folder_provider_identity().await.as_ref()
            != Some(&(account.clone(), instance.clone()))
        {
            return Err(unavailable());
        }
        let existing = {
            let inventory = self.0.lock().map_err(|_| unavailable())?;
            if inventory.context.as_ref() != Some(context) || inventory.failed {
                return Err(unavailable());
            }
            inventory.session.clone()
        };
        let session = if let Some(session) = existing {
            session
        } else {
            let session = match client
                .open_native_folder_session_with_actions(account.clone(), instance.clone())
                .await
            {
                Ok(session) => session,
                Err(centeral_sdk::Error::Rejected { code, .. })
                    if code == "native_folder_capacity" =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            };
            let candidate = Session {
                abort: session.abort_handle(),
                transport: Arc::new(tokio::sync::Mutex::new(session)),
                active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            };
            let mut inventory = self.0.lock().map_err(|_| unavailable())?;
            if inventory.context.as_ref() != Some(context) || inventory.failed {
                candidate.abort.abort();
                return Err(unavailable());
            }
            if let Some(existing) = &inventory.session {
                candidate.abort.abort();
                existing.clone()
            } else {
                inventory.session = Some(candidate.clone());
                candidate
            }
        };
        let (binding, attach) = {
            let mut inventory = self.0.lock().map_err(|_| unavailable())?;
            if inventory.context.as_ref() != Some(context) || inventory.failed {
                return Err(unavailable());
            }
            if let Some((expected, binding)) = inventory
                .rows
                .iter()
                .find(|(expected, _)| expected.id == set.id)
            {
                if !expected.same_attachment_configuration(set)
                    || binding.bundle != bundle
                    || binding.account_public_key != account
                    || binding.provider_instance != instance
                {
                    inventory.disconnect();
                    return Err(unavailable());
                }
                (binding.clone(), false)
            } else {
                inventory.sequence = inventory.sequence.checked_add(1).ok_or_else(unavailable)?;
                (
                    NativeFolderBinding {
                        account_public_key: account,
                        provider_instance: instance,
                        attachment_incarnation: format!(
                            "{}:{}:{}",
                            context.generation, inventory.sequence, set.id
                        ),
                        bundle,
                        mode: match set.mode {
                            centeralsync_core::SyncMode::SendReceive => {
                                ManagedSyncMode::SendReceive
                            }
                            centeralsync_core::SyncMode::SendOnly => ManagedSyncMode::SendOnly,
                            centeralsync_core::SyncMode::ReceiveOnly => {
                                ManagedSyncMode::ReceiveOnly
                            }
                        },
                    },
                    true,
                )
            }
        };
        session
            .active
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let mut run = SessionRun {
            session: session.clone(),
            binding: binding.clone(),
            owners: self.clone(),
            action_publisher: None,
            closed: false,
        };
        let result = async {
            let mut transport = session.transport.lock().await;
            if attach && let Err(error) = transport.attach(binding.clone()).await {
                return Err((false, error));
            }
            transport
                .begin_with_actions(&binding.attachment_incarnation)
                .await
                .map_err(|error| (true, error))
        }
        .await;
        let action_key = match result {
            Ok(key) => key,
            Err((false, centeral_sdk::Error::Rejected { code, .. }))
                if code == "native_folder_capacity" =>
            {
                // Explicit admission-capacity refusal dispatched no run/data and
                // leaves the retained session's other attachments unchanged.
                run.closed = true;
                return Ok(None);
            }
            Err(_) => return Err(unavailable()),
        };
        if let Some(key) = action_key {
            // Resolving an advisory publisher never delays the admitted run indefinitely.
            run.action_publisher = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                controller.native_folder_action_publisher(&binding, &key),
            )
            .await
            .ok()
            .flatten();
        }
        {
            let mut inventory = self.0.lock().map_err(|_| unavailable())?;
            if inventory.context.as_ref() != Some(context) || inventory.failed {
                return Err(unavailable());
            }
            if attach {
                inventory.rows.push((set.clone(), binding));
            }
        }
        // Cancellation at any later boundary aborts via SessionRun::drop.
        run.closed = false;
        Ok(Some(run))
    }
    fn fail(&self, failed: &Session) {
        if let Ok(mut inventory) = self.0.lock()
            && inventory
                .session
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&current.transport, &failed.transport))
        {
            inventory.failed = true;
            inventory.rows.clear();
            failed.abort.abort();
        }
    }
}
fn unavailable() -> centeralsync_core::Error {
    centeralsync_core::Error::Centeral("The admitted folder execution session closed. No operation was retried through another connection.".into())
}

pub(super) struct SessionRun {
    session: Session,
    binding: NativeFolderBinding,
    owners: Owners,
    action_publisher: Option<NativeFolderActionPublisher>,
    closed: bool,
}
impl SessionRun {
    pub(super) fn route(&self, engine: &mut centeralsync_core::SyncEngine) {
        engine.set_native_folder_session_with_action_publisher(
            self.session.transport.clone(),
            self.binding.attachment_incarnation.clone(),
            self.action_publisher.clone(),
        );
    }
    async fn complete(mut self, completion: Option<FolderRunCompletion>) {
        // Original engine and outer read already closed. Reporting failure must
        // not turn known committed sync into a failed/replayable data operation.
        let result = self
            .session
            .transport
            .lock()
            .await
            .complete(&self.binding.attachment_incarnation, completion)
            .await;
        if result.is_err() {
            self.owners.fail(&self.session);
        }
        self.closed = true;
    }
}
impl Drop for SessionRun {
    fn drop(&mut self) {
        if !self.closed {
            self.session.abort.abort();
            self.owners.fail(&self.session);
        }
        self.session
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}
pub(super) struct FinishedRun {
    pub guard: SessionRun,
    pub completion: Option<FolderRunCompletion>,
}
impl FinishedRun {
    pub(super) async fn publish(self) {
        self.guard.complete(self.completion).await;
    }
}
