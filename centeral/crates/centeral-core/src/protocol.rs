use crate::{Error, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

/// Writes a big-endian length-prefixed message.
pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_FRAME_SIZE {
        return Err(Error::Protocol("frame exceeds maximum size".into()));
    }
    writer.write_u32(payload.len() as u32).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a big-endian length-prefixed message.
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>> {
    let length = reader.read_u32().await? as usize;
    if length > MAX_FRAME_SIZE {
        return Err(Error::Protocol("frame exceeds maximum size".into()));
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload).await?;
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_round_trip() {
        let (mut a, mut b) = tokio::io::duplex(64);
        let send = tokio::spawn(async move { write_frame(&mut a, b"hello").await });
        assert_eq!(read_frame(&mut b).await.unwrap(), b"hello");
        send.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn oversized_receive_is_rejected_before_allocation() {
        let header = (MAX_FRAME_SIZE as u32 + 1).to_be_bytes();
        let mut bytes = header.as_slice();
        assert!(read_frame(&mut bytes).await.is_err());
    }
}
