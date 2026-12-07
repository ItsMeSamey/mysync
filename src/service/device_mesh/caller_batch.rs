//! Exact-set caller enrollment. Policy preparation precedes every session start.
use super::*;

const MAX_SELECTED_DEVICES: usize = 32;

// Test-only original-controller checkpoint. No global hook, detached task or
// synthetic success path. Dropping the test's release guard unblocks the original
// future so normal Stop/epoch validation still controls its remaining work.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BatchPoint {
    Saved,
    Started(usize),
}
#[cfg(test)]
type BatchWait = (
    BatchPoint,
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);
#[cfg(test)]
pub(super) struct BatchCheckpoint {
    waiting: Mutex<Option<BatchWait>>,
}
#[cfg(test)]
struct ReleaseCheckpoint(Option<tokio::sync::oneshot::Sender<()>>);
#[cfg(test)]
impl Drop for ReleaseCheckpoint {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}
#[cfg(test)]
impl BatchCheckpoint {
    fn new(
        point: BatchPoint,
    ) -> (
        Arc<Self>,
        tokio::sync::oneshot::Receiver<()>,
        ReleaseCheckpoint,
    ) {
        let (reached, observed) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        (
            Arc::new(Self {
                waiting: Mutex::new(Some((point, reached, released))),
            }),
            observed,
            ReleaseCheckpoint(Some(release)),
        )
    }
    async fn reach(&self, point: BatchPoint) -> Result<()> {
        let waiting = {
            let mut waiting = self
                .waiting
                .lock()
                .map_err(|_| "batch test checkpoint poisoned")?;
            if waiting
                .as_ref()
                .is_none_or(|(wanted, _, _)| *wanted != point)
            {
                return Ok(());
            }
            waiting.take()
        };
        if let Some((_, reached, released)) = waiting {
            let _ = reached.send(());
            let _ = released.await;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct DeviceMeshSetReview {
    devices: Vec<String>,
    stops: Vec<String>,
    bindings: Arc<Mutex<Option<Vec<Binding>>>>,
}
impl DeviceMeshSetReview {
    pub fn devices(&self) -> &[String] {
        &self.devices
    }
    /// Complete existing operation set that must retire before replacing the selected set.
    pub fn stops_devices(&self) -> &[String] {
        &self.stops
    }
}

fn selected_keys(devices: &[String]) -> Result<Vec<[u8; 32]>> {
    if devices.is_empty()
        || devices.len() > MAX_SELECTED_DEVICES
        || devices.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err("Choose a bounded sorted set of distinct own devices".into());
    }
    devices
        .iter()
        .map(|device| {
            let key = crate::service::decode_public_key(device)?;
            if hex::encode(key) != *device {
                return Err("Use the exact canonical device identity".into());
            }
            Ok(key)
        })
        .collect()
}

impl DeviceMeshController {
    async fn set_bindings(&self, keys: &[[u8; 32]]) -> Result<Vec<Binding>> {
        let mut bindings: Vec<Binding> = Vec::with_capacity(keys.len());
        for key in keys {
            let binding = self.binding(*key).await?;
            if let Some(first) = bindings.first()
                && (binding.account != first.account
                    || binding.local != first.local
                    || binding.provider != first.provider
                    || binding.epoch != first.epoch
                    || binding.book != first.book
                    || binding.app != first.app
                    || binding.owned != first.owned)
            {
                return Err(
                    "Account, policy or owned operations changed during device-set review".into(),
                );
            }
            bindings.push(binding);
        }
        Ok(bindings)
    }

    /// Review only explicitly selected current own devices. This starts no work.
    pub async fn review_devices(&self, devices: &[String]) -> Result<DeviceMeshSetReview> {
        let keys = selected_keys(devices)?;
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let bindings = self.set_bindings(&keys).await?;
        let first = bindings.first().ok_or("No selected devices")?;
        let stops = if bindings.iter().any(policy_changes) || !first.owned.is_empty() {
            first.owned.iter().map(hex::encode).collect()
        } else {
            Vec::new()
        };
        Ok(DeviceMeshSetReview {
            devices: devices.to_vec(),
            stops,
            bindings: Arc::new(Mutex::new(Some(bindings))),
        })
    }

    /// Consume one exact-set review. All selected addresses and durable operation
    /// identities exist before any coordinator starts. This is not an atomic
    /// activation: failures retain original saved operations for explicit cleanup.
    /// No helper, platform lease, interface or route is created here.
    pub async fn enable_devices_reviewed(
        &self,
        review: DeviceMeshSetReview,
    ) -> Result<Vec<DeviceMeshSnapshot>> {
        let reviewed = review
            .bindings
            .lock()
            .map_err(|_| "mesh set review poisoned")?
            .take()
            .ok_or("Mesh set review already consumed")?;
        let keys = selected_keys(&review.devices)?;
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        if self.set_bindings(&keys).await? != reviewed {
            return Err(
                "Selected device, policy or connection changed; review the set again".into(),
            );
        }
        let first = reviewed.first().ok_or("No selected devices")?;
        let epoch = if reviewed.iter().any(policy_changes) || !first.owned.is_empty() {
            let epoch = service.mesh.request_caller_stop_if(first.epoch)?;
            stop_locked(service).await?;
            service.mesh.check_caller_epoch(epoch)?;
            epoch
        } else {
            first.epoch
        };
        service.mesh.check_caller_epoch(epoch)?;
        let owner = match service.mesh.caller_owner()? {
            Some(owner) => owner,
            None => owner::Owner::open(service, true).await?,
        };
        let mut book = owner.caller_book(service).await?;
        // Every selected address is prepared before capturing any peer policy.
        // Each existing durable update remains independently recoverable; there
        // is no cross-file transaction or silent address reassignment.
        for device in std::iter::once(first.local).chain(keys.iter().copied()) {
            if book.address(device).is_err() {
                service.mesh.check_caller_epoch(epoch)?;
                owner
                    .include_device(service, book.revision(), device)
                    .await?;
                book = owner.caller_book(service).await?;
            }
        }
        if !book.enabled() {
            service.mesh.check_caller_epoch(epoch)?;
            owner.save_enabled(service, book.revision(), true).await?;
            book = owner.caller_book(service).await?;
        }
        service.mesh.check_caller_epoch(epoch)?;
        register_reviewed(service, first.app.as_ref()).await?;
        service.mesh.check_caller_epoch(epoch)?;
        let old = owner.caller_journal(service, false).await?;
        let mut next = old
            .clone()
            .unwrap_or_else(|| store::Journal::new(first.account, first.local));
        let mut intents = Vec::with_capacity(keys.len());
        for device in &keys {
            intents.push(next.allocate(*device, first.provider.clone(), book.revision(), MTU)?);
        }
        // One journal publication precedes every capture/start, including peers
        // whose setup will later fail. Never retry by allocating new identities.
        owner.save_caller(service, old.as_ref(), &next).await?;
        #[cfg(test)]
        if let Some(checkpoint) = &self.batch_checkpoint {
            checkpoint.reach(BatchPoint::Saved).await?;
        }
        let mut starts = Vec::with_capacity(intents.len());
        for intent in intents {
            service.mesh.check_caller_epoch(epoch)?;
            starts.push(
                coordinator::Review::capture(
                    service,
                    APP,
                    intent.device,
                    book.revision(),
                    intent.operation,
                    MTU,
                )
                .await?
                .for_caller(epoch),
            );
        }
        #[cfg(test)]
        let starts = starts.into_iter().enumerate();
        #[cfg(not(test))]
        let starts = starts.into_iter();
        for start in starts {
            #[cfg(test)]
            let (index, start) = start;
            service.mesh.check_caller_epoch(epoch)?;
            service.mesh.start_reviewed(service, start).await?;
            #[cfg(test)]
            if let Some(checkpoint) = &self.batch_checkpoint {
                checkpoint.reach(BatchPoint::Started(index + 1)).await?;
            }
        }
        let mut snapshots = Vec::with_capacity(review.devices.len());
        for device in &review.devices {
            snapshots.push(self.snapshot(device).await?);
        }
        Ok(snapshots)
    }

    /// Per-peer observations, not a single atomic readiness receipt. Native
    /// enrollment revalidates the exact complete set at packet-lease creation.
    pub async fn snapshots(&self, devices: &[String]) -> Result<Vec<DeviceMeshSnapshot>> {
        selected_keys(devices)?;
        let mut snapshots = Vec::with_capacity(devices.len());
        for device in devices {
            snapshots.push(self.snapshot(device).await?);
        }
        Ok(snapshots)
    }
}

#[cfg(test)]
#[path = "caller_batch_failure_tests.rs"]
mod failure_tests;
#[cfg(test)]
#[path = "caller_batch_tests.rs"]
mod tests;
