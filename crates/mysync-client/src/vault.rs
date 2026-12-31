// SPDX-License-Identifier: MIT
//! MyPass vault transport. Uses the same authenticated SDK, scoped resource,
//! generation checks and writer lock as the MySync vault command.
use super::{ffi, text, MysyncIdentity, MysyncSlice, Status};
use std::{
    collections::BTreeSet, fs::File, os::{fd::FromRawFd,unix::{fs::OpenOptionsExt, net::UnixStream as Socket}},
    time::Duration,
};
use tokio::{io::{AsyncReadExt,AsyncWriteExt},net::UnixStream};
use centeral_sdk::{
    Client,
    conditional_kv::{KvMutation, KvMutationOutcome, KvMutationTarget, MAX_VALUE_BYTES as MAX},
    default_endpoint_path,
    protocol::*,
};
use sha2::{Digest, Sha256};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const APP: &str = "org.smallthingz.mypass";
const RESOURCE: &str = "account-only-v1:mypass.logins.v1";

fn valid(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[derive(PartialEq)]
struct Roster {
    account: String,
    local: String,
    active: BTreeSet<String>,
}

async fn roster(client: &Client) -> Result<Roster> {
    let (account, _) = client.identity().await?;
    let devices = client.devices().await?;
    let mut seen = BTreeSet::new();
    let mut local = None;
    let mut active = BTreeSet::new();
    for d in devices {
        if !valid(&d.id) || !seen.insert(d.id.clone()) {
            return Err("invalid device".into());
        }
        if d.current && (d.revoked || local.replace(d.id.clone()).is_some()) {
            return Err("invalid owner".into());
        }
        if !d.revoked {
            active.insert(d.id);
        }
    }
    if !valid(&account) || active.len() > 128 {
        return Err("invalid roster".into());
    }
    Ok(Roster {
        account,
        local: local.ok_or("no owner")?,
        active,
    })
}

async fn target(
    client: &Client,
    account: &str,
) -> Result<KvMutationTarget> {
    // Existing registrations can carry other protocols. Never overwrite them.
    let registration = match client.app_registration_binding().await? {
        Some(binding) => binding,
        None => {
            client
                .register_app("MyPass", vec![])
                .await?;
            client
                .app_registration_binding()
                .await?
                .ok_or("missing app")?
        }
    };
    registration.validate_for(APP)?;
    if registration.account_public_key != account {
        return Err("account changed".into());
    }
    let resource = client
        .register_resource(
            RESOURCE,
            "MyPass passwords",
            ResourceKind::KeyValue,
            [(
                ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
            )]
            .into(),
        )
        .await?;
    if resource.key.resource_id != RESOURCE
        || resource
            .metadata
            .get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY)
            .map(String::as_str)
            != Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1)
    {
        return Err("resource scope changed".into());
    }
    let target = KvMutationTarget {
        registration,
        resource,
    };
    target.validate_for(APP)?;
    Ok(target)
}

// A zero-length conditional read checks the full value and exact resource
// without retransmitting a multi-MiB envelope.
async fn verify(
    client: &Client,
    target: &KvMutationTarget,
    id: &str,
    hash: Option<&str>,
) -> Result<()> {
    let snapshot = client
        .kv_get_snapshot_range_if_current(target, id, 0, 0, hash)
        .await?;
    if snapshot.content_hash.as_deref() != hash || snapshot.value.is_some() != hash.is_some() {
        return Err("snapshot changed".into());
    }
    Ok(())
}

struct Session {
    source: Client,
    client: Client,
    peers: Roster,
}

impl Session {
    async fn connect() -> Result<Self> {
        let source = Client::connect(APP).await?;
        let client = source.pin_provider_generation().await?;
        let peers = roster(&client).await?;
        Ok(Self { source, client, peers })
    }

    async fn check(&self) -> Result<()> {
        if roster(&self.client).await? != self.peers
            || !self.client.shares_pinned_provider_generation(&self.source.pin_provider_generation().await?)
        {
            return Err("provider changed".into());
        }
        Ok(())
    }

    async fn exchange(&self, mut socket: UnixStream, fields: bool) -> Result<Status> {
        let lock=File::options().create(true).append(true).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(default_endpoint_path().with_file_name("mypass-sync.lock"))?;
        if !lock.metadata()?.is_file() {return Ok(Status::Unavailable);}
        match lock.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(Status::Busy),
            Err(e) => return Err(e.into()),
        }
        self.check().await?;
        let client = &self.client;
        let peers = &self.peers;
        let target = target(client, &peers.account).await?;
        if fields {
            socket.write_all(b"MPFLD3\0\x01").await?;
        }
        socket.write_all(peers.local.as_bytes()).await?;
        if fields {
            socket.write_u16(peers.active.len() as u16).await?;
            for device in &peers.active {
                socket.write_all(device.as_bytes()).await?;
            }
        }
        let mut total = 0usize;
        let mut local = None;
        for id in &peers.active {
            let value = client.kv_get(RESOURCE,id).await?;
            let hash = value.as_ref().map(|bytes|hex::encode(Sha256::digest(bytes)));
            verify(client,&target,id,hash.as_deref()).await?;
            if let Some(bytes) = value {
                total += bytes.len();
                if bytes.is_empty() || bytes.len()>MAX || total>32*1024*1024 {
                    return Err("size".into());
                }
                socket.write_u32(bytes.len() as u32).await?;
                socket.write_all(id.as_bytes()).await?;
                socket.write_all(&bytes).await?;
            }
            if id==&peers.local { local=hash; }
        }
        self.check().await?;
        socket.write_u32(0).await?;
        socket.flush().await?;

        let mut length = [0;4];
        if socket.read(&mut length[..1]).await? == 0 {
            return Ok(Status::Cancelled);
        }
        socket.read_exact(&mut length[1..]).await?;
        let size = u32::from_be_bytes(length) as usize;
        if !(1..=MAX).contains(&size) { return Ok(Status::Invalid); }
        let mut next = vec![0;size];
        socket.read_exact(&mut next).await?;
        if socket.read(&mut [0]).await? != 0 { return Ok(Status::Invalid); }
        let hash = hex::encode(Sha256::digest(&next));
        self.check().await?;
        verify(client, &target, &peers.local, local.as_deref()).await?;
        if local.as_ref()!=Some(&hash) {
            let mutation = KvMutation::Put {key:peers.local.clone(),value:next};
            if !matches!(client.kv_mutate_if_current(&target,mutation).await?, KvMutationOutcome::Applied {..}) {
                return Ok(Status::Unknown);
            }
            verify(client,&target,&peers.local,Some(&hash)).await?;
        }
        self.check().await?;
        if fields {
            socket.write_all(&[1]).await?;
            socket.flush().await?;
        }
        Ok(Status::Ok)
    }
}

fn run(seconds:u64, on_failure:Status, task:impl Future<Output=Result<Status>>) -> Status {
    if tokio::runtime::Handle::try_current().is_ok() {return Status::Busy;}
    let Ok(runtime)=tokio::runtime::Builder::new_current_thread().enable_all().build() else {return Status::Internal;};
    let result=runtime.block_on(async {tokio::time::timeout(Duration::from_secs(seconds),task).await});
    runtime.shutdown_background();
    match result {
        Ok(Ok(status))=>status,
        _=>on_failure,
    }
}

/// # Safety
/// Out must point to writable storage for exactly one MysyncIdentity.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_vault_identity(out:*mut MysyncIdentity)->i32 {
    ffi(|| {
        if out.is_null() {return Status::Invalid;}
        unsafe {out.write(MysyncIdentity{account:[0;64],device:[0;64]});}
        let mut result=None;
        let status=run(5,Status::Unavailable,async {
            let session=Session::connect().await?;
            session.check().await?;
            result=Some(MysyncIdentity{
                account:session.peers.account.as_bytes().try_into()?,
                device:session.peers.local.as_bytes().try_into()?,
            });
            Ok(Status::Ok)
        });
        if let Some(id)=result {unsafe {out.write(id);}}
        status
    })
}

/// # Safety
/// Account must be readable for the duration of this call. The caller transfers
/// exclusive ownership of a connected Unix stream fd, even on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mysync_v1_vault_exchange(account:MysyncSlice,fd:libc::c_int,fields:u32)->i32 {
    ffi(|| {
        if fd<0 { return Status::Invalid; }
        let socket=unsafe {Socket::from_raw_fd(fd)};
        let Ok(account)=(unsafe { text(account,64) }) else {return Status::Invalid;};
        if !valid(account) || fields>1 || socket.peer_addr().is_err() || socket.set_nonblocking(true).is_err() {
            return Status::Invalid;
        }
        run(60,Status::Unknown,async move {
            let socket=UnixStream::from_std(socket)?;
            let session=Session::connect().await?;
            if session.peers.account!=account {return Ok(Status::AccountChanged);}
            session.exchange(socket,fields==1).await
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, os::fd::IntoRawFd};

    #[test]
    fn malformed_calls_close_transferred_stream_without_opening_provider() {
        assert_eq!(unsafe { mysync_v1_vault_identity(std::ptr::null_mut()) }, Status::Invalid as i32);
        for (value, mode) in [([b'a';64], 2), ([b'F';64], 1), ([0;64], 0)] {
            let account = MysyncSlice { data: value.as_ptr(), len: value.len() };
            let (socket, mut peer) = Socket::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let status = unsafe { mysync_v1_vault_exchange(account, socket.into_raw_fd(), mode) };
            assert_eq!(status, Status::Invalid as i32);
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn timeout_drops_blocked_exchange_and_reports_uncertainty() {
        let (socket, mut peer) = Socket::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        let status = run(0, Status::Unknown, async move {
            UnixStream::from_std(socket)?.read_u32().await?;
            Ok(Status::Ok)
        });
        assert_eq!(status, Status::Unknown);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }
}
