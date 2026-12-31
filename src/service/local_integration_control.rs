//! Control's established account-private portable-data actor.
//!
//! This module is a child of local_integration::own_data. The parent
//! establishes the actual verified Control process/package, exact original
//! service, captured account and active same-account writer roster. The
//! common dispatcher consumes the retained identity/epoch and mode-5 confirmation once.
//! No app ID, resource selector, credentials or peer grant enters here.
use super::*;
use centeral_sdk::control_portable_exchange::{
    CONTROL_CHUNK_BYTES, CONTROL_HEAD_WAIT_SECS, ControlHeadEvent, ControlPortableCommand, encode_control_roster, read_control_command,
    writer_for,
};
use centeral_sdk::resource_exchange::{self, Reply};

const CONTROL_APP: &str = "app.smallthingz.control";
const CONTROL_RESOURCE: &str = "account-only-v1:control.browser-sync.v1";
const CONTROL_LABEL: &str = "Control settings and scripts";

struct ControlHeadWake {
    subscription: resource_wake::ResourceWakeSubscription,
}
// Existing desktop CCS1 envelope plus the account/resource seal overhead.
const MAX_SEALED: usize = CONTROL_CHUNK_BYTES + 512;

fn control_envelope(key: &str, bytes: Vec<u8>) -> Result<Vec<u8>, &'static str> {
    writer_for(key)?;
    if bytes.len() > CONTROL_CHUNK_BYTES {
        return Err("Control portable chunk exceeds bound");
    }
    // Reuse the command's owned chunk allocation. Only the historical
    // key prefix is added; no duplicate full cleartext staging buffer.
    let prefix = 6 + key.len();
    let mut out = bytes;
    let size = out.len();
    out.reserve(prefix);
    out.resize(size + prefix, 0);
    out.copy_within(0..size, prefix);
    out[..4].copy_from_slice(b"CCS1");
    out[4..6].copy_from_slice(&(key.len() as u16).to_be_bytes());
    out[6..prefix].copy_from_slice(key.as_bytes());
    Ok(out)
}

fn control_open_envelope(key: &str, bytes: Vec<u8>) -> Result<Vec<u8>, &'static str> {
    writer_for(key)?;
    if bytes.len() < 6 || !bytes.starts_with(b"CCS1") {
        return Err("Control portable envelope invalid");
    }
    let n = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    if n != key.len()
        || bytes.get(6..6 + n) != Some(key.as_bytes())
        || bytes.len() - 6 - n > CONTROL_CHUNK_BYTES
    {
        return Err("Control portable envelope invalid");
    }
    // Reuse the decrypted allocation without retaining a second full value.
    let mut bytes = bytes;
    let len = bytes.len() - 6 - n;
    bytes.copy_within(6 + n.., 0);
    bytes[len..].fill(0);
    bytes.truncate(len);
    Ok(bytes)
}

fn exact_control_resource(resource: &ResourceRecord) -> bool {
    resource.key.app_id == CONTROL_APP
        && resource.key.resource_id == CONTROL_RESOURCE
        && resource.kind == ResourceKind::KeyValue
        && resource.display_name == CONTROL_LABEL
        && resource.metadata.len() == 1
        && resource
            .metadata
            .get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY)
            .map(String::as_str)
            == Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1)
}

fn live(io: &mut impl PasswordsTransport) -> Result<(), &'static str> {
    io.check_live()
        .map_err(|_| "Original Control application owner changed")
}

impl OwnDataExchange {
    fn control_roster(&self) -> Result<&BTreeSet<String>, &'static str> {
        // Only the parent OS-bound descriptor constructor can populate this
        // immutable roster; the same parent guard compares it under state
        // admission (including final backend read/mutation admission).
        if self.owner.descriptor.namespace() != CONTROL_APP
            || !self.owner.descriptor.known_control()
        {
            return Err("Original Control application owner unavailable");
        }
        self.owner
            .expected_active
            .as_ref()
            .ok_or("Original Control roster unavailable")
    }

    /// Keep the exact resource identity captured at bind. A desktop is
    /// allowed to seed the historic app/resource if absent, just as the
    /// original desktop helper did. Android's ordinary portable client has
    /// never seeded: it waits for the existing authenticated desktop seed.
    async fn bind_control_target(
        &self,
        seed_allowed: bool,
        io: &mut impl PasswordsTransport,
    ) -> Result<KvMutationTarget, String> {
        self.control_roster()?;
        self.verify().await?;
        let present = {
            let state = self.service.state.lock().await;
            let _owner = admit(&self.service, &state, CONTROL_APP)?;
            live(io)?;
            state
                .resources
                .iter()
                .any(|row| row.key.app_id == CONTROL_APP && row.key.resource_id == CONTROL_RESOURCE)
        };
        if !present {
            if !seed_allowed {
                return Err("Control portable desktop seed unavailable".into());
            }
            // The original OwnDataOwner permits only this registered
            // historical descriptor; register_resource_bound atomically
            // retains the same owner and creates the app row if absent.
            let registration = ResourceRegistration {
                id: CONTROL_RESOURCE.into(),
                display_name: CONTROL_LABEL.into(),
                kind: ResourceKind::KeyValue,
                metadata: BTreeMap::from([(
                    ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                    ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
                )]),
            };
            match self
                .service
                .register_resource_bound(CONTROL_APP, registration, None, || {
                    io.check_live().is_ok()
                })
                .await
            {
                Response::Resource(row) if exact_control_resource(&row) => {}
                // No success or retry permission after an uncertain seed.
                _ => return Err("Control portable seed unavailable or outcome unknown".into()),
            }
        }
        let target = self.target(CONTROL_RESOURCE).await?;
        self.verify_control_target(&target, io).await?;
        Ok(target)
    }

    async fn verify_control_target(
        &self,
        target: &KvMutationTarget,
        io: &mut impl PasswordsTransport,
    ) -> Result<(), String> {
        let state = self.service.state.lock().await;
        self.check_control_target(&state, target, io)?;
        Ok(())
    }

    fn check_control_target(
        &self,
        state: &ServiceState,
        target: &KvMutationTarget,
        io: &mut impl PasswordsTransport,
    ) -> Result<(), String> {
        self.control_roster()?;
        live(io)?;
        let _owner = admit(&self.service, state, CONTROL_APP)?;
        self.control_target_locked(state, target)
    }

    fn control_target_locked(
        &self,
        state: &ServiceState,
        target: &KvMutationTarget,
    ) -> Result<(), String> {
        if target.validate_for(CONTROL_APP).is_err()
            || !exact_control_resource(&target.resource)
            || self
                .service
                .app_registration_binding(state, CONTROL_APP)
                .map_err(|_| "Original Control registration changed")?
                .as_ref()
                != Some(&target.registration)
            || !state.resources.iter().any(|row| row == &target.resource)
            || state
                .pending_resource_deletions
                .contains(&target.resource.key)
        {
            return Err("Original Control portable target changed".into());
        }
        Ok(())
    }

    /// Open or seal the same captured account/resource binding, never a
    /// replacement selected by re-reading current registration. The service
    /// holds its exact state/owner admission lock during the local key use.
    async fn control_crypt(
        &self,
        target: &KvMutationTarget,
        value: Vec<u8>,
        seal: bool,
        io: &mut impl PasswordsTransport,
    ) -> Result<Vec<u8>, String> {
        let state = self.service.state.lock().await;
        self.control_roster()?;
        live(io)?;
        let _owner = admit(&self.service, &state, CONTROL_APP)?;
        self.control_target_locked(&state, target)?;
        let key = self
            .service
            .state_key
            .as_ref()
            .ok_or("Original Control account key unavailable")?;
        let key = derive_app_data_key(key, CONTROL_APP, CONTROL_RESOURCE);
        Ok(if seal {
            seal_app_data(&key, value)?
        } else {
            open_app_data(&key, value)?
        })
    }

    async fn control_read(
        &self,
        target: &KvMutationTarget,
        key: String,
        io: &mut impl PasswordsTransport,
    ) -> Result<Reply, String> {
        if !self.control_roster()?.contains(writer_for(&key)?) {
            return Err("Control portable writer unavailable".into());
        }
        let Response::ValueRange(snapshot) = self
            .service
            .conditional_kv_read_full_owned(CONTROL_APP, target.clone(), key.clone(), || {
                io.check_live().is_ok()
            })
            .await
        else {
            return Err("Original Control portable snapshot unavailable".into());
        };
        self.finish_control_snapshot(target, &key, snapshot, io).await
    }

    // The full snapshot was materialized under the exact original target,
    // owner and resource lifecycle guard. Its immutable bytes are the
    // read's linearization point; a later replicated write does not
    // retroactively invalidate this read. Authorization remains live
    // through account key use and final delivery.
    async fn finish_control_snapshot(
        &self,
        target: &KvMutationTarget,
        key: &str,
        snapshot: centeral_sdk::ValueRange,
        io: &mut impl PasswordsTransport,
    ) -> Result<Reply, String> {
        let Some(sealed) = snapshot.value else {
            if snapshot.total_size != 0 || snapshot.content_hash.is_some() {
                return Err("Original Control portable snapshot invalid".into());
            }
            self.verify_control_target(target, io).await?;
            return Ok(Reply::Absent);
        };
        let hash = snapshot
            .content_hash
            .ok_or("Original Control portable snapshot invalid")?;
        let size = snapshot.total_size;
        if sealed.is_empty()
            || sealed.len() > MAX_SEALED
            || sealed.len() as u64 != size
            || hex::encode(Sha256::digest(&sealed)) != hash
        {
            return Err("Original Control portable snapshot invalid".into());
        }
        let opened = self.control_crypt(target, sealed, false, io).await?;
        // Recheck the original authority, not the current value. Returning
        // a previously admitted immutable snapshot is valid even when a
        // later writer has already committed a different value.
        self.verify_control_target(target, io).await?;
        Ok(Reply::Value(control_open_envelope(key, opened)?))
    }

    async fn control_write(
        &self,
        target: &KvMutationTarget,
        key: String,
        bytes: Vec<u8>,
        io: &mut impl PasswordsTransport,
    ) -> Result<Reply, String> {
        self.control_roster()?;
        if writer_for(&key)? != self.local || bytes.len() > CONTROL_CHUNK_BYTES {
            return Err("Control portable local writer required".into());
        }
        let value = self
            .control_crypt(target, control_envelope(&key, bytes)?, true, io)
            .await?;
        if value.len() > MAX_SEALED {
            return Err("Control portable sealed value exceeds bound".into());
        }
        // Exact owner and roster are rechecked under the real mutation
        // admission/queue commitment by the shared OwnDataOwner guard.
        match self
            .service
            .conditional_kv_mutation_owned(
                CONTROL_APP,
                target.clone(),
                KvMutation::Put { key, value },
                || io.check_live().is_ok(),
            )
            .await
        {
            Response::KvMutation(KvMutationOutcome::Applied { .. }) => Ok(Reply::Applied),
            Response::KvMutation(KvMutationOutcome::Rejected { .. }) => Ok(Reply::Rejected),
            _ => Ok(Reply::Unknown),
        }
    }

    async fn bind_control_heads(&self, target: &KvMutationTarget, io: &mut impl ControlRetainedTransport) -> Result<ControlHeadWake, String> {
        // Serialize with the ordinary replica actor's capture/commit/publish.
        // The first receipt is always a full snapshot request to the client.
        let _lifecycle = tokio::time::timeout(std::time::Duration::from_secs(35),
            self.service.resource_lifecycle_lock(&storage_id(&target.resource.key)).lock_owned()).await
            .map_err(|_| "Control head subscription unavailable")?;
        let state = self.service.state.lock().await;
        self.check_control_target(&state, target, io)?;
        let registry = &self.service.local_integrations.resource_wake;
        let subscription = registry.subscribe_control_heads(&state, target.resource.clone())?;
        Ok(ControlHeadWake { subscription })
    }

    async fn wait_control_heads(&self, target: &KvMutationTarget, io: &mut impl ControlRetainedTransport,
        wake: &mut ControlHeadWake) -> Result<ControlHeadEvent, String> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(CONTROL_HEAD_WAIT_SECS);
        loop {
            let revalidate = self.service.event_notify.notified();
            tokio::pin!(revalidate);
            revalidate.as_mut().enable();
            {
                let state = self.service.state.lock().await;
                self.check_control_target(&state, target, io)?;
                if wake.subscription.take_current(&state) { return Ok(ControlHeadEvent::Changed); }
            }
            if tokio::time::Instant::now() >= deadline { return Ok(ControlHeadEvent::ReconcileTimeout); }
            let retired = io.control_retirement_signal().map_err(|_| "Original Control wait unavailable")?;
            tokio::select! {
                _ = retired => return Err("Original Control wait retired".into()),
                _ = revalidate => {},
                changed = wake.subscription.wait_control_head() => { changed?; },
                _ = tokio::time::sleep_until(deadline) => {},
            }
        }
    }

    /// Once the shared verified dispatcher confirmed ORE1 mode 5, bind one
    /// immutable original target and return active roster, then process
    /// bounded sequential commands on that retained original transport.
    /// There is no retry, implicit rebind or generic own-data operation.
    pub(in crate::service) async fn serve_control_confirmed(
        self,
        io: &mut impl ControlRetainedTransport,
        seed_allowed: bool,
    ) -> Result<(), String> {
        io.start_control_frame().map_err(|_|"Original Control frame unavailable")?;
        let target = self.bind_control_target(seed_allowed, io).await?;
        let active = self.control_roster()?.iter().cloned().collect::<Vec<_>>();
        let roster = encode_control_roster(&active, &self.local)?;
        self.verify_control_target(&target, io).await?;
        resource_exchange::write_reply(io, &Reply::Value(roster))?;
        io.finish_control_frame().map_err(|_|"Original Control frame unavailable")?;
        let mut head_wake: Option<ControlHeadWake> = None;
        loop {
            live(io)?;
            let command = read_control_command(io)?;
            self.verify_control_target(&target, io).await?;
            let reply = match command {
                ControlPortableCommand::Read { key } => self.control_read(&target, key, io).await,
                ControlPortableCommand::Write { key, bytes } => {
                    self.control_write(&target, key, bytes, io).await
                }
                ControlPortableCommand::WaitHeads => {
                    let event = if let Some(wake) = head_wake.as_mut() {
                        // A genuine local idle wait owns no 40s frame timer.
                        // Re-arm the ordinary frame timer before any reply.
                        io.finish_control_frame().map_err(|_| "Original Control wait unavailable")?;
                        let result = self.wait_control_heads(&target, io, wake).await;
                        io.start_control_frame().map_err(|_| "Original Control frame unavailable")?;
                        result?
                    } else {
                        head_wake = Some(self.bind_control_heads(&target, io).await?);
                        ControlHeadEvent::Initial
                    };
                    Ok(Reply::Value(vec![event as u8]))
                }
                ControlPortableCommand::Close => {
                    resource_exchange::write_reply(io, &Reply::Applied)?;
                    return Ok(());
                }
            };
            let reply = match reply {
                Ok(Reply::Unknown) => {
                    // EOF/transport failure is Unknown, not a retry token.
                    return Err("Original Control portable mutation outcome unknown".into());
                }
                Ok(value) => value,
                Err(_) => Reply::Rejected,
            };
            // If the committed mutation's owner retires before replying, do
            // not manufacture a rejection/applied receipt for a new owner.
            self.verify_control_target(&target, io).await?;
            resource_exchange::write_reply(io, &reply)?;
            if reply == Reply::Rejected {
                return Err("Original Control portable operation rejected".into());
            }
            io.finish_control_frame().map_err(|_|"Original Control frame unavailable")?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn historical_ccs1_envelope_key_and_empty_are_exact() {
        let key = format!("writer/{}/index", "a".repeat(64));
        let value = b"existing control bytes".to_vec();
        let mut former = b"CCS1".to_vec();
        former.extend_from_slice(&(key.len() as u16).to_be_bytes());
        former.extend_from_slice(key.as_bytes());
        former.extend_from_slice(&value);
        assert_eq!(control_envelope(&key, value.clone()).unwrap(), former);
        assert_eq!(control_open_envelope(&key, former.clone()).unwrap(), value);
        assert!(
            control_open_envelope(&format!("writer/{}/index", "b".repeat(64)), former.clone())
                .is_err()
        );
        for malformed in [vec![], b"CCS1".to_vec(), b"CCS1\0\x01x".to_vec()] {
            assert!(control_open_envelope(&key, malformed).is_err());
        }
        assert_eq!(
            control_open_envelope(&key, control_envelope(&key, vec![]).unwrap()).unwrap(),
            Vec::<u8>::new()
        );
    }

    struct Live {
        checks: usize,
        reject_at: Option<usize>,
    }
    impl Read for Live {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            unreachable!("direct actor test does not read input")
        }
    }
    impl Write for Live {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            unreachable!("direct actor test does not write output")
        }
        fn flush(&mut self) -> std::io::Result<()> {
            unreachable!("direct actor test does not flush output")
        }
    }
    impl PasswordsTransport for Live {
        fn check_live(&mut self) -> std::io::Result<()> {
            self.checks += 1;
            if self.reject_at == Some(self.checks) {
                Err(std::io::Error::other("Original synthetic OS owner retired"))
            } else {
                Ok(())
            }
        }
    }
    impl ControlRetainedTransport for Live {
        fn start_control_frame(&mut self) -> std::io::Result<()> { self.check_live() }
        fn finish_control_frame(&mut self) -> std::io::Result<()> { self.check_live() }
        fn control_retirement_signal(&self) -> std::io::Result<impl std::future::Future<Output=std::io::Result<()>>+'_> {
            Ok(std::future::pending())
        }
    }
    fn living() -> Live {
        Live {
            checks: 0,
            reject_at: None,
        }
    }
    fn device(id: u8, current: bool, revoked: bool) -> DeviceRecord {
        DeviceRecord {
            id: char::from(id).to_string().repeat(64),
            name: "Owned fixture".into(),
            platform: "test".into(),
            added_at: 1,
            last_seen_at: 1,
            current,
            revoked,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_actor_real_storage_preserves_seed_cipher_and_stale_owner() {
        use futures::FutureExt;
        use std::panic::AssertUnwindSafe;
        let directory = tempfile::tempdir().unwrap();
        let service =
            CenteralService::open_with_state_key(directory.path().to_path_buf(), Some([7; 32]))
                .unwrap();
        let checked = AssertUnwindSafe(async {
            let account = "a".repeat(64);
            let local = "b".repeat(64);
            let peer = "c".repeat(64);
            service.set_local_public_key(account.clone()).await.unwrap();
            {
                let mut state = service.state.lock().await;
                state.current_device_id = local.clone();
                state.devices = vec![
                    device(b'b', true, false),
                    device(b'c', false, false),
                    device(b'd', false, true),
                ];
                service.persist(&state).unwrap();
            }
            let actor = open_descriptor(
                service.clone(),
                account.clone(),
                OwnDataDescriptor::control(),
                None,
            )
            .await
            .unwrap();
            assert!(
                actor
                    .bind_control_target(false, &mut living())
                    .await
                    .is_err()
            );
            assert!(service.state.lock().await.apps.is_empty());
            assert!(service.state.lock().await.resources.is_empty());
            let target = actor
                .bind_control_target(true, &mut living())
                .await
                .unwrap();
            assert!(exact_control_resource(&target.resource));
            let android_existing = actor
                .bind_control_target(false, &mut living())
                .await
                .unwrap();
            assert_eq!(target, android_existing);
            assert_eq!(
                actor
                    .control_roster()
                    .unwrap()
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>(),
                [local.clone(), peer.clone()]
            );
            let local_key = format!("writer/{local}/index");
            let peer_key = format!("writer/{peer}/index");
            let revoked_key = format!("writer/{}/index", "d".repeat(64));
            // Synthetic authorized linked peer, actual existing peer-frame
            // dispatcher, backend append, encrypted registry and typed actor.
            // No direct publish or bypass of account scope/generation checks.
            let remote = [0xcc;32];
            service.peer_accounts.write().unwrap().insert(remote, account.clone());
            service.account_scope_received_hello.record_authenticated(remote, 17, true);
            let mut incoming = service.clone();
            incoming.peer_event_generation = Some((remote, 17));
            assert!(incoming.peer_is_trusted(remote).await);
            assert!(incoming.scope_capable_incoming(remote));
            let frame = |sequence: u64, counter: u64, key: &str, value: Vec<u8>| {
                let block = centeral_core::kv::KvOp::put(key, value, centeral_core::kv::Revision { counter, writer: remote })
                    .unwrap().encode().unwrap();
                PeerFrame::ResourceMutation {
                    group_id: String::new(), resource: target.resource.clone(),
                    mutation_id: format!("{sequence:016x}{}{}{}", peer, storage_id(&target.resource.key), "00".repeat(8)),
                    mutation: ResourceMutation::CoreBlock { block },
                }
            };
            let sealed = actor.control_crypt(&target, control_envelope(&peer_key,b"remote head".to_vec()).unwrap(), true, &mut living()).await.unwrap();
            // First bind deliberately queues ahead of the actual mutation
            // while no subscription exists. The decode-before-lock path must
            // retain this candidate, or the accepted head is silently lost.
            let lifecycle = service.resource_lifecycle_lock(&storage_id(&target.resource.key)).lock_owned().await;
            let mut live_bind = living();
            let binding = actor.bind_control_heads(&target, &mut live_bind);
            tokio::pin!(binding);
            assert!(futures::poll!(binding.as_mut()).is_pending());
            let delivery = incoming.handle_peer_frame(remote, frame(1, 500, &peer_key, sealed.clone()));
            tokio::pin!(delivery);
            assert!(futures::poll!(delivery.as_mut()).is_pending());
            drop(lifecycle);
            let (heads, ()) = tokio::join!(binding, delivery);
            let mut heads = heads.unwrap();
            assert_eq!(tokio::time::timeout(std::time::Duration::from_secs(1),
                actor.wait_control_heads(&target, &mut living(), &mut heads)).await.unwrap().unwrap(), ControlHeadEvent::Changed);
            assert_eq!(actor.control_read(&target,peer_key.clone(),&mut living()).await.unwrap(),Reply::Value(b"remote head".to_vec()));
            // Exact replay, a lower winner, and a remote blob are not a
            // logical head change even though the latter is a real mutation.
            let stale = actor.control_crypt(&target, control_envelope(&peer_key,b"old head".to_vec()).unwrap(), true, &mut living()).await.unwrap();
            let blob_key = format!("writer/{peer}/blob/{}/0","e".repeat(64));
            let blob = actor.control_crypt(&target, control_envelope(&blob_key,b"chunk".to_vec()).unwrap(), true, &mut living()).await.unwrap();
            incoming.handle_peer_frame(remote, frame(1,500,&peer_key,sealed.clone())).await;
            incoming.handle_peer_frame(remote, frame(2,499,&peer_key,stale)).await;
            incoming.handle_peer_frame(remote, frame(3,501,&blob_key,blob)).await;
            assert!(!heads.subscription.take_current(&*service.state.lock().await));
            assert_eq!(actor.control_read(&target,blob_key,&mut living()).await.unwrap(),Reply::Value(b"chunk".to_vec()));
            // Two actual newer durable heads before the next receipt
            // coalesce, while the subsequent snapshot sees the latest data.
            for (sequence, counter, value) in [(4,502,b"next".to_vec()),(5,503,b"latest".to_vec())] {
                let sealed = actor.control_crypt(&target,control_envelope(&peer_key,value).unwrap(),true,&mut living()).await.unwrap();
                incoming.handle_peer_frame(remote,frame(sequence,counter,&peer_key,sealed)).await;
            }
            assert_eq!(actor.wait_control_heads(&target,&mut living(),&mut heads).await.unwrap(),ControlHeadEvent::Changed);
            assert!(!heads.subscription.take_current(&*service.state.lock().await));
            assert_eq!(actor.control_read(&target,peer_key.clone(),&mut living()).await.unwrap(),Reply::Value(b"latest".to_vec()));
            assert_eq!(
                actor
                    .control_read(&target, local_key.clone(), &mut living())
                    .await
                    .unwrap(),
                Reply::Absent
            );
            assert_eq!(
                actor
                    .control_read(&target, peer_key.clone(), &mut living())
                    .await
                    .unwrap(),
                Reply::Value(b"latest".to_vec())
            );
            assert!(
                actor
                    .control_read(&target, revoked_key, &mut living())
                    .await
                    .is_err()
            );
            assert!(
                actor
                    .control_write(&target, peer_key, vec![1], &mut living())
                    .await
                    .is_err()
            );
            // An exact previously stored CCS1 ciphertext must open via the
            // same account/resource seal, without rekeying or replacing it.
            let mut former = b"CCS1".to_vec();
            former.extend_from_slice(&(local_key.len() as u16).to_be_bytes());
            former.extend_from_slice(local_key.as_bytes());
            former.extend_from_slice(b"historical fixture bytes");
            let old_cipher = actor
                .control_crypt(&target, former, true, &mut living())
                .await
                .unwrap();
            assert!(matches!(
                actor
                    .service
                    .conditional_kv_mutation_owned(
                        CONTROL_APP,
                        target.clone(),
                        KvMutation::Put {
                            key: local_key.clone(),
                            value: old_cipher
                        },
                        || true,
                    )
                    .await,
                Response::KvMutation(KvMutationOutcome::Applied { .. })
            ));
            assert_eq!(
                actor
                    .control_read(&target, local_key.clone(), &mut living())
                    .await
                    .unwrap(),
                Reply::Value(b"historical fixture bytes".to_vec())
            );
            assert_eq!(
                actor
                    .control_write(&target, local_key.clone(), vec![], &mut living())
                    .await
                    .unwrap(),
                Reply::Applied
            );
            assert_eq!(
                actor
                    .control_read(&target, local_key.clone(), &mut living())
                    .await
                    .unwrap(),
                Reply::Value(vec![])
            );
            let value = vec![0x5a; CONTROL_CHUNK_BYTES];
            assert_eq!(
                actor
                    .control_write(&target, local_key.clone(), value.clone(), &mut living())
                    .await
                    .unwrap(),
                Reply::Applied
            );
            assert_eq!(
                actor
                    .control_read(&target, local_key.clone(), &mut living())
                    .await
                    .unwrap(),
                Reply::Value(value)
            );
            // Deterministic actual backend race: capture a real guarded,
            // complete immutable snapshot, then commit a different actual
            // value before completing that same original read. The old
            // second hash lookup rejects this exact interleaving.
            let Response::ValueRange(snapshot)=actor.service
                .conditional_kv_read_full_owned(CONTROL_APP,target.clone(),local_key.clone(),||true).await
            else { panic!("original complete snapshot unavailable"); };
            let original_hash=snapshot.content_hash.clone().expect("actual snapshot digest");
            assert_eq!(actor.control_write(&target,local_key.clone(),vec![],&mut living()).await.unwrap(),Reply::Applied);
            assert!(matches!(
                actor.service.conditional_kv_read_range_owned(CONTROL_APP,target.clone(),local_key.clone(),0,0,Some(original_hash),||true).await,
                Response::Error{code,..} if code=="snapshot_changed"
            ));
            assert_eq!(
                actor.finish_control_snapshot(&target,&local_key,snapshot,&mut living()).await.unwrap(),
                Reply::Value(vec![0x5a;CONTROL_CHUNK_BYTES])
            );
            assert_eq!(
                actor.control_read(&target,local_key.clone(),&mut living()).await.unwrap(),
                Reply::Value(vec![])
            );
            let Response::ValueRange(stale_snapshot)=actor.service
                .conditional_kv_read_full_owned(CONTROL_APP,target.clone(),local_key.clone(),||true).await
            else { panic!("original stale snapshot fixture unavailable"); };
            let Response::ValueRange(retiring_snapshot)=actor.service
                .conditional_kv_read_full_owned(CONTROL_APP,target.clone(),local_key.clone(),||true).await
            else { panic!("original retiring snapshot fixture unavailable"); };
            assert!(actor.finish_control_snapshot(&target,&local_key,retiring_snapshot,&mut Live{checks:0,reject_at:Some(1)}).await.is_err());

            let before = service.state.lock().await.kv_revision_sequences.clone();
            let before_mutation = service
                .state
                .lock()
                .await
                .resource_mutation_sequences
                .clone();
            // First live check is the local seal, second is actual shared
            // mutation queue admission: no append when original owner retires.
            let mut retired_at_commit = Live {
                checks: 0,
                reject_at: Some(2),
            };
            assert_ne!(
                actor
                    .control_write(
                        &target,
                        local_key.clone(),
                        b"never".to_vec(),
                        &mut retired_at_commit
                    )
                    .await
                    .unwrap(),
                Reply::Applied
            );
            assert_eq!(retired_at_commit.checks, 2);
            {
                let mut state = service.state.lock().await;
                assert_eq!(state.kv_revision_sequences, before);
                assert_eq!(state.resource_mutation_sequences, before_mutation);
                // The same actual admission lock must reject the captured
                // roster if the original remote writer is revoked.
                state
                    .devices
                    .iter_mut()
                    .find(|row| row.id == peer)
                    .unwrap()
                    .revoked = true;
                service.persist(&state).unwrap();
            }
            assert!(
                actor
                    .control_read(&target, local_key.clone(), &mut living())
                    .await
                    .is_err()
            );
            assert!(actor.finish_control_snapshot(&target,&local_key,stale_snapshot,&mut living()).await.is_err());
            assert!(actor.wait_control_heads(&target, &mut living(), &mut heads).await.is_err());
            let changed = actor
                .control_write(&target, local_key.clone(), b"stale".to_vec(), &mut living())
                .await;
            assert!(changed.is_err() || changed.unwrap() != Reply::Applied);
            let state = service.state.lock().await;
            assert_eq!(state.kv_revision_sequences, before);
            assert_eq!(state.resource_mutation_sequences, before_mutation);
            assert_eq!(state.resources, [target.resource.clone()]);
            assert_eq!(state.apps.len(), 1);
        })
        .catch_unwind()
        .await;
        service.local_integrations.shutdown().await.unwrap();
        service.controlled.stop();
        service.relay_tasks.close();
        service.pairing_invite_tasks.close();
        service.controlled.join().await;
        service.relay_tasks.shutdown().await;
        service.pairing_invite_tasks.shutdown().await;
        service.backends.shutdown().await.unwrap();
        if let Err(error) = checked {
            std::panic::resume_unwind(error);
        }
    }
}
