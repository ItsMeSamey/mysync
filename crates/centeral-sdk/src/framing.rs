use crate::{Error, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_MESSAGE: usize = 16 * 1024 * 1024;

struct BoundedJsonBuffer {
    bytes: Vec<u8>,
    exceeded: bool,
}

impl BoundedJsonBuffer {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(8 * 1024),
            exceeded: false,
        }
    }
}

impl std::io::Write for BoundedJsonBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let Some(new_len) = self.bytes.len().checked_add(buf.len()) else {
            self.exceeded = true;
            return Err(std::io::Error::other("message exceeds 16 MiB"));
        };
        if new_len > MAX_MESSAGE {
            self.exceeded = true;
            return Err(std::io::Error::other("message exceeds 16 MiB"));
        }
        self.bytes
            .try_reserve_exact(buf.len())
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialize_bounded(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut buffer = BoundedJsonBuffer::new();
    if let Err(error) = serde_json::to_writer(&mut buffer, value) {
        if buffer.exceeded {
            return Err(Error::Protocol("message exceeds 16 MiB".into()));
        }
        return Err(Error::Json(error));
    }
    Ok(buffer.bytes)
}

pub(crate) async fn write_json<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &impl Serialize,
) -> Result<()> {
    let bytes = serialize_bounded(value)?;
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub(crate) async fn read_json<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<T> {
    let length = reader.read_u32().await? as usize;
    if length > MAX_MESSAGE {
        return Err(Error::Protocol("message exceeds 16 MiB".into()));
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_serializer_rejects_oversized_json_before_returning_a_buffer() {
        let value = "x".repeat(MAX_MESSAGE);
        let error = serialize_bounded(&value).unwrap_err();
        assert!(matches!(error, Error::Protocol(message) if message == "message exceeds 16 MiB"));
    }

    #[test]
    fn bounded_serializer_preserves_normal_json() {
        let value = vec!["one", "two", "three"];
        assert_eq!(serialize_bounded(&value).unwrap(), serde_json::to_vec(&value).unwrap());
    }
}
