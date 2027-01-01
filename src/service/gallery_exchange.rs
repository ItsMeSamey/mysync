//! The local selection is never populated from replicated metadata.
use super::{gallery_owner::NAMESPACE, gallery_record::*, *};
use centeral_core::kv::KvOp;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Binding {
    pub(super) account: String,
    pub(super) phone: String,
    pub(super) desktop: String,
    pub(super) incarnation: String,
}

impl Binding {
    pub(super) fn current<'a>(
        &'a self,
        state: &ServiceState,
        resource: &ResourceRecord,
    ) -> Option<Pair<'a>> {
        if resource.key.app_id != NAMESPACE
            || resource.key.resource_id != "account-only-v1:mygallery-images-v1"
            || resource.kind != ResourceKind::KeyValue
            || resource.display_name != "MyGallery"
            || resource.metadata.len() != 1
            || !scoped_local_owner(state, resource)
            || resource.public_key != self.incarnation
            || state.local_public_key != self.account
            || self.phone == self.desktop
            || (state.current_device_id != self.phone && state.current_device_id != self.desktop)
        {
            return None;
        }
        for id in [&self.phone, &self.desktop] {
            let mut devices = state.devices.iter().filter(|row| row.id == *id);
            let device = devices.next()?;
            if devices.next().is_some()
                || device.revoked
                || device.current != (state.current_device_id == *id)
            {
                return None;
            }
        }
        Some(Pair {
            account: &self.account,
            phone: &self.phone,
            desktop: &self.desktop,
        })
    }
}

fn verified<'a>(pair: Pair<'_>, incarnation: &str, op: &'a KvOp) -> Option<&'a [u8]> {
    Record {
        pair,
        incarnation,
        key: &op.key,
        counter: op.revision.counter,
        writer: &hex::encode(op.revision.writer),
    }
    .verify(op.value.as_deref()?)
}

impl CenteralService {
    // Called under the resource lifecycle lock, after ordinary peer admission.
    pub(super) async fn gallery_accepts(&self, resource: &ResourceRecord, op: &KvOp) -> bool {
        let binding = {
            let state = self.state.lock().await;
            let Some(binding) = &state.gallery_binding else {
                return false;
            };
            if binding.current(&state, resource).is_none() {
                return false;
            }
            binding.clone()
        };
        let pair = Pair {
            account: &binding.account,
            phone: &binding.phone,
            desktop: &binding.desktop,
        };
        let Some(value) = verified(pair, &resource.public_key, op) else {
            return false;
        };
        let Ok(previous) = self
            .materialize_kv_entry_with_backend(resource, &op.key, &self.backends)
            .await
        else {
            return false;
        };
        let writer = hex::encode(op.revision.writer);
        let actor = Origin {
            account: pair.account,
            device: &writer,
        };
        let prior = match &previous {
            None => Prior::Absent,
            Some(old) => {
                if old.revision.writer != op.revision.writer
                    || old.revision.counter >= op.revision.counter
                {
                    return false;
                }
                let Some(bytes) = verified(pair, &resource.public_key, old) else {
                    return false;
                };
                Prior::Verified(actor, bytes)
            }
        };
        matches!(
            decide(
                Some(pair),
                Some(actor),
                &op.key,
                prior,
                Operation::Put(value)
            ),
            Decision::Commit { .. }
        )
    }
}

impl CenteralService {
    pub(super) fn gallery_binding<'a>(
        &self,
        state: &'a ServiceState,
        resource: &ResourceRecord,
    ) -> Option<&'a Binding> {
        self.local_own_data_owner.as_ref()?;
        let binding = state.gallery_binding.as_ref()?;
        binding.current(state, resource)?;
        Some(binding)
    }

    pub(super) async fn gallery_read(
        &self,
        binding: &Binding,
        resource: &ResourceRecord,
        key: &str,
        backend: &BackendWorker,
    ) -> Result<Option<Vec<u8>>, String> {
        let pair = binding.pair();
        let op = self
            .materialize_kv_entry_with_backend(resource, key, backend)
            .await
            .map_err(|_| "Gallery read failed")?;
        let Some(op) = op else {
            let reader = Origin {
                account: pair.account,
                device: pair.phone,
            };
            return match decide(Some(pair), Some(reader), key, Prior::Absent, Operation::Get) {
                Decision::Absent => Ok(None),
                _ => Err("Invalid Gallery key".into()),
            };
        };
        verified(pair, &resource.public_key, &op)
            .map(|value| Some(value.to_vec()))
            .ok_or_else(|| "Unverified Gallery record".into())
    }

    pub(super) async fn gallery_prepare(
        &self,
        state: &ServiceState,
        resource: &ResourceRecord,
        key: &str,
        value: &[u8],
    ) -> Option<bool> {
        let binding = self.gallery_binding(state, resource)?;
        let pair = binding.pair();
        let op = self
            .materialize_kv_entry_with_backend(resource, key, &self.backends)
            .await
            .ok()?;
        let actor = Origin {
            account: pair.account,
            device: &state.current_device_id,
        };
        let prior = match &op {
            None => Prior::Absent,
            Some(old) => {
                if hex::encode(old.revision.writer) != actor.device {
                    return None;
                }
                Prior::Verified(actor, verified(pair, &resource.public_key, old)?)
            }
        };
        match decide(Some(pair), Some(actor), key, prior, Operation::Put(value)) {
            Decision::Commit { .. } => Some(true),
            Decision::Unchanged => Some(false),
            _ => None,
        }
    }

    pub(super) fn gallery_seal(
        &self,
        state: &ServiceState,
        resource: &ResourceRecord,
        key: &str,
        value: &[u8],
        counter: u64,
    ) -> Option<Vec<u8>> {
        let network = self.network.as_ref()?;
        if hex::encode(network.local_public_key()) != state.current_device_id {
            return None;
        }
        let pair = self.gallery_binding(state, resource)?.pair();
        let record = Record {
            pair,
            incarnation: &resource.public_key,
            key,
            counter,
            writer: &state.current_device_id,
        };
        record.seal(value, |message| network.sign_device_message(message))
    }
}

impl Binding {
    fn pair(&self) -> Pair<'_> {
        Pair {
            account: &self.account,
            phone: &self.phone,
            desktop: &self.desktop,
        }
    }
}
