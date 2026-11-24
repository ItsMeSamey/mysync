//! Bounded one-shot startup sent over the original helper's inherited stdin.
use centeral_sdk::underlay::{WindowsPipeName, WindowsProcessStamp, wire::Hello};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::Instant,
};

const MAGIC: [u8; 6] = *b"CVWS\x01\x00";
const MAX_PAYLOAD: usize = 4096;
const MAX_ATTACH: Duration = Duration::from_secs(120);
pub const CLEANUP_GRACE: Duration = Duration::from_secs(10);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsAdapterStartup {
    pub provider: WindowsProcessStamp,
    pub pipe: WindowsPipeName,
    pub hello: Hello,
    pub attach_by_unix_ms: u64,
    pub lease_expires_at_unix_seconds: u64,
}

pub fn unix_ms() -> io::Result<u64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid())?;
    elapsed.as_millis().try_into().map_err(|_| invalid())
}

impl WindowsAdapterStartup {
    fn validate(&self) -> io::Result<()> {
        if !self.provider.is_well_formed()
            || !self.hello.binding.is_valid()
            || self.pipe.nonce == [0; 32]
            || self.hello.ticket.0 == [0; 32]
            || self
                .lease_expires_at_unix_seconds
                .checked_mul(1000)
                .is_none()
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn deadlines(&self) -> io::Result<(Instant, Instant)> {
        self.validate()?;
        let monotonic_now = Instant::now();
        let unix_now = unix_ms()?;
        let attach = Duration::from_millis(self.attach_by_unix_ms.saturating_sub(unix_now));
        let lease = Duration::from_millis(
            (self.lease_expires_at_unix_seconds * 1000).saturating_sub(unix_now),
        );
        if attach.is_zero() || attach > MAX_ATTACH || lease.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok((
            monotonic_now.checked_add(attach).ok_or_else(invalid)?,
            monotonic_now.checked_add(lease).ok_or_else(invalid)?,
        ))
    }

    pub fn encode(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let payload = serde_json::to_vec(self).map_err(|_| invalid())?;
        if !(1..=MAX_PAYLOAD).contains(&payload.len()) {
            return Err(invalid());
        }
        let mut frame = Vec::with_capacity(8 + payload.len());
        frame.extend(MAGIC);
        frame.extend((payload.len() as u16).to_be_bytes());
        frame.extend(payload);
        Ok(frame)
    }

    fn payload_length(header: [u8; 8]) -> io::Result<usize> {
        let len = usize::from(u16::from_be_bytes([header[6], header[7]]));
        if header[..6] != MAGIC || !(1..=MAX_PAYLOAD).contains(&len) {
            return Err(invalid());
        }
        Ok(len)
    }

    fn decode(payload: &[u8]) -> io::Result<Self> {
        let startup: Self = serde_json::from_slice(payload).map_err(|_| invalid())?;
        startup.validate()?;
        Ok(startup)
    }

    pub fn read(input: &mut impl Read) -> io::Result<Self> {
        let mut header = [0u8; 8];
        input.read_exact(&mut header)?;
        let mut payload = vec![0u8; Self::payload_length(header)?];
        input.read_exact(&mut payload)?;
        Self::decode(&payload)
    }

    pub(crate) async fn read_async(input: &mut (impl AsyncRead + Unpin)) -> io::Result<Self> {
        let mut header = [0u8; 8];
        input.read_exact(&mut header).await?;
        let mut payload = vec![0u8; Self::payload_length(header)?];
        input.read_exact(&mut payload).await?;
        Self::decode(&payload)
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Windows adapter startup",
    )
}
