//! State-owned native execution session. One authenticated connection multiplexes
//! this standalone controller's attachments and remains alive between completed runs.
//! Original work cancellation aborts that connection; no reconnect or ordinary
//! request fallback occurs after Attach/Begin on the affected attempt.
use centeral_sdk::folder_run::{FolderRunBundle, FolderRunCompletion, NativeFolderBinding};
use centeral_sdk::managed_sync::ManagedSyncMode;
use centeral_sdk::native_folder_session::NativeFolderSessionContext as Context;
use centeral_sdk::native_folder_session::{NativeFolderSession, NativeFolderSessionAbort};
use centeralsync_core::SyncSet;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub(super) struct Owners(Arc<Mutex<Inventory>>);
#[derive(Default)]
struct Inventory {
    context: Option<Context>,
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
    pub(super) fn retire(&self) {
        if let Ok(mut inventory) = self.0.lock() {
            inventory.disconnect();
            inventory.context = None;
        }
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
    pub(super) fn reconcile(&self, account: Option<&str>, sets: Option<&[SyncSet]>) {
        let Ok(mut inventory) = self.0.lock() else {
            return;
        };
        let valid = inventory
            .context
            .as_ref()
            .is_none_or(|context| Some(context.account_public_key.as_str()) == account)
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
    /// Only the original serial Files task calls this. Pre-session observation
    /// unavailability leaves legacy sync possible; once attached, errors return
    /// to that attempt and cannot replay its I/O through an ordinary Client.
    pub(super) async fn begin(
        &self,
        set: &SyncSet,
    ) -> centeralsync_core::Result<Option<SessionRun>> {
        let app_id = centeralsync_core::APP_ID;
        let client = centeral_sdk::Client::connect(app_id)
            .await
            .map_err(centeralsync_core::Error::from)?
            .pin_provider_generation()
            .await
            .map_err(centeralsync_core::Error::from)?;
        let capability = client
            .native_folder_capability()
            .await
            .map_err(centeralsync_core::Error::from)?;
        let context = match capability {
            centeral_sdk::native_folder_session::NativeFolderCapability::Available(context) => {
                context
            }
            centeral_sdk::native_folder_session::NativeFolderCapability::ReportingUnavailable(
                _,
            ) => return Ok(None),
        };
        let account = context.account_public_key.clone();
        let instance = context.provider_instance.clone();
        if set.account_id.as_deref() != Some(account.as_str()) || !set.enabled {
            return Err(unavailable());
        }
        {
            let mut inventory = self.0.lock().map_err(|_| unavailable())?;
            if inventory.context.as_ref() != Some(&context) {
                inventory.disconnect();
                inventory.context = Some(context.clone());
                inventory.failed = false;
            }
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
        if client.native_folder_provider_identity().await.ok().as_ref() != Some(&context) {
            return Err(unavailable());
        }
        let existing = {
            let inventory = self.0.lock().map_err(|_| unavailable())?;
            if inventory.context.as_ref() != Some(&context) || inventory.failed {
                return Err(unavailable());
            }
            inventory.session.clone()
        };
        let session = if let Some(session) = existing {
            session
        } else {
            let session = match client
                .open_native_folder_session(account.clone(), instance.clone())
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
            if inventory.context.as_ref() != Some(&context) || inventory.failed {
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
            if inventory.context.as_ref() != Some(&context) || inventory.failed {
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
                            context.provider_instance, inventory.sequence, set.id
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
            closed: false,
        };
        let result = async {
            let mut transport = session.transport.lock().await;
            if attach && let Err(error) = transport.attach(binding.clone()).await {
                return Err((false, error));
            }
            transport
                .begin(&binding.attachment_incarnation)
                .await
                .map_err(|error| (true, error))
        }
        .await;
        if let Err((begin_sent, error)) = result {
            if !begin_sent
                && matches!(&error, centeral_sdk::Error::Rejected { code, .. } if code == "native_folder_capacity")
            {
                // Explicit admission-capacity refusal dispatched no run/data and
                // leaves the retained session's other attachments unchanged.
                run.closed = true;
                return Ok(None);
            }
            return Err(unavailable());
        }
        {
            let mut inventory = self.0.lock().map_err(|_| unavailable())?;
            if inventory.context.as_ref() != Some(&context) || inventory.failed {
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
    pub(super) async fn sync(
        &self,
        engine: &mut centeralsync_core::SyncEngine,
        set: &SyncSet,
    ) -> (
        Result<centeralsync_core::SyncReport, String>,
        Option<FinishedRun>,
    ) {
        engine.clear_native_folder_session();
        let run = match self.begin(set).await {
            Ok(run) => run,
            Err(error) => return (Err(error.to_string()), None),
        };
        if let Some(run) = run {
            run.route(engine);
            let result = engine
                .sync_expected_observed_completion(set, &mut |_| {})
                .await;
            let completion = result
                .as_ref()
                .ok()
                .and_then(|result| result.completed.clone());
            (
                result
                    .map(|result| result.report)
                    .map_err(|error| error.to_string()),
                Some(FinishedRun {
                    guard: run,
                    completion,
                }),
            )
        } else {
            (
                engine
                    .sync_expected(set)
                    .await
                    .map_err(|error| error.to_string()),
                None,
            )
        }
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
    closed: bool,
}
impl SessionRun {
    pub(super) fn route(&self, engine: &mut centeralsync_core::SyncEngine) {
        engine.set_native_folder_session(
            self.session.transport.clone(),
            self.binding.attachment_incarnation.clone(),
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
