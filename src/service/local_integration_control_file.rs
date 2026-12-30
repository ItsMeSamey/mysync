//! Verified Control-only linked-device metadata. The provider's common
//! owner/epoch dispatch supplies the actual base service, account/local
//! identity and original OS-bound transport. No generic app selector,
//! account administration or caller path enters this module.
#![cfg(all(target_os = "linux", feature = "desktop-provider-owner"))]
use super::*;
use crate::direct_file_sender::{self, APP_ID as FILE_APP};
use centeral_sdk::app_unregister::AppRegistrationBinding;
use centeral_sdk::control_file_exchange::{
    ControlFileDevice, ControlFileObservation, ControlFilePhase, ControlFileReceipt,
    ControlFileRoster, ControlFileSelection,
};
use centeral_sdk::file_transfer::PROTOCOL;

#[path="local_integration_control_file/native_direct_file_read.rs"]
mod native_direct_file_read;
pub(in crate::service) use native_direct_file_read::run_native_control_file;
#[path="local_integration_control_file/registry.rs"]
mod registry;
pub(in crate::service) use registry::{Registry,serve};

fn control_file_live(io: &mut impl PasswordsTransport) -> Result<(), String> {
    io.check_live()
        .map_err(|_| "Original Control file owner changed".into())
}

/// One native owned state snapshot. Names/peer identities are available
/// only for this specialized, OS-authenticated file selector, not to the
/// generic ordinary app-data roster.
pub(in crate::service) struct ControlFileSnapshot {
    account: String,
    local: String,
    owner: String,
    devices: Vec<DeviceRecord>,
    registration: Option<AppRegistrationBinding>,
    provider_generation:Option<String>,
}

/// Original reviewed file actor binding. Metadata alone is not the
/// user's authorization or a reusable transfer admission token.
#[derive(Clone)]
pub(in crate::service) struct ControlReviewedFileOwner {
    pub(in crate::service) account: String,
    pub(in crate::service) local: String,
    pub(in crate::service) owner: String,
    pub(in crate::service) peer: String,
    pub(in crate::service) peer_added_at: u64,
    pub(in crate::service) registration: AppRegistrationBinding,
    pub(in crate::service) review: String,
}

fn exact_current_local(
    service: &CenteralService,
    state: &ServiceState,
    account: &str,
    local: &str,
) -> bool {
    !service.local_integrations.closed.load(Ordering::Acquire)
        && hex(account, 64)
        && hex(local, 64)
        && state.local_public_key == account
        && state.current_device_id == local
        && {
            let mut current = state.devices.iter().filter(|row| row.current);
            current
                .next()
                .is_some_and(|row| row.id == local && !row.revoked)
                && current.next().is_none()
        }
}

fn active_devices(state: &ServiceState) -> Result<Vec<DeviceRecord>, String> {
    let mut devices = state.devices.clone();
    devices.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    if devices.len() > MAX_ACCOUNT_DEVICES
        || devices
            .iter()
            .any(|row| !hex(&row.id, 64) || (row.current && row.revoked))
        || devices.windows(2).any(|pair| pair[0].id == pair[1].id)
        || devices.iter().filter(|row| row.current).count() != 1
    {
        return Err("Original Control file roster invalid".into());
    }
    devices.retain(|row| !row.revoked);
    // Preserve exact historical account helper owner digest. Heartbeats do
    // not cause a new review. Peer added_at/incarnation remains in the hash.
    for row in &mut devices {
        row.last_seen_at = 0;
    }
    Ok(devices)
}

impl ControlFileSnapshot {
    /// Caller is actual known Control route after common identity/epoch mode
    /// confirmation. Read-only: no app registration, peer grant or offer.
    pub(in crate::service) async fn capture(
        service: &CenteralService,
        account: &str,
        local: &str,
        need_registration: bool,
        io: &mut impl PasswordsTransport,
    ) -> Result<Self, String> {
        control_file_live(io)?;
        let state = service.state.lock().await;
        control_file_live(io)?;
        if !exact_current_local(service, &state, account, local) {
            return Err("Original Control file account or device changed".into());
        }
        // DesktopStatus::wait(None, 0) is an immediate snapshot of its
        // committed owner revision (no wait/permit). Keeping State prevents
        // account/roster mutation between this revision and the rows.
        let (_, revision) = service
            .desktop_status
            .wait(None, 0)
            .await
            .ok_or("Original Control file owner revision unavailable")?;
        let devices = active_devices(&state)?;
        let owner = hex::encode(Sha256::digest(
            serde_json::to_vec(&(&account, &devices, revision))
                .map_err(|_| "Original Control file owner unavailable")?,
        ));
        let registration = if need_registration {
            let registration = service
                .app_registration_binding(&state, FILE_APP)
                .map_err(|_| "Original Control file registration changed")?
                .ok_or("Original Control file registration unavailable")?;
            registration
                .validate_for(FILE_APP)
                .map_err(|_| "Original Control file registration invalid")?;
            if registration.account_public_key != account
                || !registration
                    .app
                    .protocols
                    .iter()
                    .any(|value| value == PROTOCOL)
            {
                return Err("Original Control file registration changed".into());
            }
            Some(registration)
        } else {
            None
        };
        control_file_live(io)?;
        Ok(Self {
            account: account.into(),
            local: local.into(),
            owner,
            devices,
            registration,
            provider_generation:state.session_write_generation.as_ref().and_then(|generation|
                generation.current_for(&service.provider_write_generation)).map(str::to_owned),
        })
    }

    pub(in crate::service) fn roster(&self) -> ControlFileRoster {
        ControlFileRoster {
            owner: self.owner.clone(),
            devices: self
                .devices
                .iter()
                .map(|row| ControlFileDevice {
                    id: row.id.clone(),
                    name: row.name.clone(),
                    platform: row.platform.clone(),
                    local: row.current,
                })
                .collect(),
        }
    }

    fn selected(&self, selection: &ControlFileSelection) -> Result<&DeviceRecord, String> {
        if selection.owner != self.owner {
            return Err("Original Control file roster changed; review again".into());
        }
        self.devices
            .iter()
            .find(|row| !row.current && !row.revoked && row.id == selection.device)
            .ok_or_else(|| "Original Control linked device unavailable; review again".into())
    }

    /// Exact old review hash domain and original fixed file registration.
    /// Computing a review never creates an offer or a resource/pairing grant.
    pub(in crate::service) fn review(
        &self,
        selection: &ControlFileSelection,
    ) -> Result<ControlReviewedFileOwner, String> {
        let peer = self.selected(selection)?;
        let registration = self
            .registration
            .as_ref()
            .ok_or("Original Control file registration unavailable")?;
        let review = direct_file_sender::review_id(
            &self.owner,
            &self.account,
            &peer.id,
            peer.added_at,
            registration,
        )?;
        Ok(ControlReviewedFileOwner {
            account: self.account.clone(),
            local: self.local.clone(),
            owner: self.owner.clone(),
            peer: peer.id.clone(),
            peer_added_at: peer.added_at,
            registration: registration.clone(),
            review,
        })
    }

    /// Status after a positive provider registry check that no retained
    /// original actor for this offer exists. Never used to infer liveness
    /// from durable progress or as permission to replay an absent receipt.
    /// private_config is the actual provider's trusted Centeral config
    /// directory, never a path received from an application command.
    pub(in crate::service) async fn durable_status_after_retirement(
        self,
        service: &CenteralService,
        selection: &ControlFileSelection,
        offer_id: &str,
        private_config: &Path,
        io: &mut impl PasswordsTransport,
    ) -> Result<ControlFileObservation, String> {
        let peer = self.selected(selection)?;
        if !hex(offer_id, 32) {
            return Err("Original Control file offer identity invalid".into());
        }
        let peer_added_at = peer.added_at;
        let peer_id = peer.id.clone();
        let account = self.account.clone();
        let local = self.local.clone();
        let id = offer_id.to_owned();
        let root = private_config
            .join("file-transfers")
            .join(&account)
            .join("direct-receipts")
            .join(&id);
        control_file_live(io)?;
        let observation = tokio::task::spawn_blocking(move || {
            // A positively persisted pre-Prepared worker failure is distinct
            // from a projected unresolved transfer or absent original.
            if let Ok(failure)=direct_file_sender::read_exact_nonadmission(&root,&account,&peer_id,peer_added_at,&id,&local){
                return Ok(ControlFileObservation::NotAdmitted(failure));
            }
            direct_file_sender::read_exact_status(&root,&account,&peer_id,peer_added_at,&id,&local)
                .and_then(typed_control_file_receipt).map(ControlFileObservation::Durable)
        }).await.map_err(|_| "Original Control file receipt unavailable")??;
        // If the caller's original roster/owner or peer incarnation changed
        // while reading, no old receipt is attributed to the new selection.
        let now = Self::capture(service, &self.account, &self.local, false, io).await?;
        if now.owner != self.owner || now.provider_generation!=self.provider_generation
            || now.selected(selection)?.added_at != peer_added_at {
            return Err("Original Control file owner changed".into());
        }
        observation
            .validate()
            .map_err(|_| "Original Control file receipt does not establish retirement")?;
        Ok(observation)
    }
}

impl ControlReviewedFileOwner {
    /// Same native state admission lock at actual file actor/session queue
    /// effect, not merely a check of externally supplied review text. Other
    /// same-account device names/heartbeats after genuine transfer admission
    /// do not break the original selected peer's active operation.
    pub(in crate::service) fn check_original_locked(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Result<(), &'static str> {
        if !exact_current_local(service, state, &self.account, &self.local)
            || service
                .app_registration_binding(state, FILE_APP)
                .map_err(|_| "Original Control file registration changed")?
                .as_ref()
                != Some(&self.registration)
        {
            return Err("Original Control file owner changed");
        }
        let mut peer = state.devices.iter().filter(|row| row.id == self.peer);
        if !peer
            .next()
            .is_some_and(|row| !row.current && !row.revoked && row.added_at == self.peer_added_at)
            || peer.next().is_some()
        {
            return Err("Original Control linked device changed");
        }
        Ok(())
    }
}

pub(in crate::service) fn typed_control_file_receipt(
    receipt: direct_file_sender::PublicReceipt,
) -> Result<ControlFileReceipt, String> {
    let phase = match receipt.status {
        "prepared" => ControlFilePhase::Prepared,
        "awaiting_acceptance" => ControlFilePhase::AwaitingAcceptance,
        "sending" => ControlFilePhase::Sending,
        "finish_dispatched" => ControlFilePhase::FinishDispatched,
        "receiver_saved_cleanup_pending" => ControlFilePhase::ReceiverSavedCleanupPending,
        "completed" => ControlFilePhase::Completed,
        "local_stopped_remote_unconfirmed" => ControlFilePhase::LocalStoppedRemoteUnconfirmed,
        "unresolved" => ControlFilePhase::Unresolved,
        _ => return Err("Original Control file receipt phase unavailable".into()),
    };
    Ok(ControlFileReceipt {
        offer_id: receipt.offer_id,
        account: receipt.account,
        device: receipt.device,
        size: receipt.size,
        sha256: receipt.sha256,
        acknowledged: receipt.acknowledged,
        phase,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use std::io::{Read, Write};
    use std::panic::AssertUnwindSafe;

    struct Live;
    impl Read for Live {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            unreachable!("capture never reads a transport frame")
        }
    }
    impl Write for Live {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            unreachable!("capture never writes a transport frame")
        }
        fn flush(&mut self) -> std::io::Result<()> {
            unreachable!("capture never flushes a transport frame")
        }
    }
    impl PasswordsTransport for Live {
        fn check_live(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn device(id: u8, current: bool, revoked: bool) -> DeviceRecord {
        DeviceRecord {
            id: char::from(id).to_string().repeat(64),
            name: "Owned".into(),
            platform: "test".into(),
            added_at: 2,
            last_seen_at: 3,
            current,
            revoked,
        }
    }

    #[tokio::test]
    async fn linked_metadata_preserves_review_owner_peer_incarnation_and_heartbeat() {
        let directory = tempfile::tempdir().unwrap();
        let service =
            CenteralService::open_with_state_key(directory.path().to_path_buf(), Some([9; 32]))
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
                    device(b'c', false, false),
                    device(b'd', false, true),
                    device(b'b', true, false),
                ];
                service.persist(&state).unwrap();
            }
            let snapshot =
                ControlFileSnapshot::capture(&service, &account, &local, false, &mut Live)
                    .await
                    .unwrap();
            let roster = snapshot.roster();
            let wire = roster.encode(&local).unwrap();
            assert_eq!(ControlFileRoster::decode(&wire, &local).unwrap(), roster);
            assert_eq!(
                roster
                    .devices
                    .iter()
                    .map(|row| row.id.clone())
                    .collect::<Vec<_>>(),
                [local.clone(), peer.clone()]
            );
            assert!(service.state.lock().await.apps.is_empty());
            let selected = ControlFileSelection {
                owner: roster.owner.clone(),
                device: peer.clone(),
            };
            assert!(snapshot.review(&selected).is_err());
            assert!(matches!(
                service
                    .handle(
                        FILE_APP,
                        Request::RegisterApp(AppRegistration {
                            display_name: "Centeral file transfers".into(),
                            protocols: vec![PROTOCOL.into()],
                        })
                    )
                    .await,
                Response::App(_)
            ));
            let snapshot =
                ControlFileSnapshot::capture(&service, &account, &local, true, &mut Live)
                    .await
                    .unwrap();
            let review = snapshot.review(&selected).unwrap();
            assert_eq!(review.peer_added_at, 2);
            registry::exercise_retained_progress(&review);
            native_direct_file_read::exercise_cleanup_only_native(&service,&review).await;
            assert!(
                snapshot
                    .review(&ControlFileSelection {
                        owner: review.owner.clone(),
                        device: local.clone()
                    })
                    .is_err()
            );
            assert!(
                snapshot
                    .review(&ControlFileSelection {
                        owner: "e".repeat(64),
                        device: peer.clone()
                    })
                    .is_err()
            );
            {
                let mut state = service.state.lock().await;
                review.check_original_locked(&service, &state).unwrap();
                state.devices[0].last_seen_at += 1;
                service.persist(&state).unwrap();
            }
            let unchanged =
                ControlFileSnapshot::capture(&service, &account, &local, true, &mut Live)
                    .await
                    .unwrap();
            assert_eq!(unchanged.review(&selected).unwrap().review, review.review);
            {
                let mut state = service.state.lock().await;
                state
                    .devices
                    .iter_mut()
                    .find(|row| row.id == peer)
                    .unwrap()
                    .added_at += 1;
                service.persist(&state).unwrap();
                assert!(review.check_original_locked(&service, &state).is_err());
            }
            let changed = ControlFileSnapshot::capture(&service, &account, &local, true, &mut Live)
                .await
                .unwrap();
            assert!(changed.review(&selected).is_err());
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
