use crate::{Error, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(crate) const MAX_MESSAGE: usize = 16 * 1024 * 1024;

struct BoundedJsonBuffer {
    bytes: Vec<u8>,
    exceeded: bool,
}

struct BoundedJsonCounter {
    bytes: usize,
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
        if new_len > self.bytes.capacity() {
            let target_capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(8 * 1024)
                .max(new_len)
                .min(MAX_MESSAGE);
            self.bytes
                .try_reserve_exact(target_capacity.saturating_sub(self.bytes.len()))
                .map_err(|error| std::io::Error::other(error.to_string()))?;
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl std::io::Write for BoundedJsonCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let Some(new_len) = self.bytes.checked_add(buf.len()) else {
            self.exceeded = true;
            return Err(std::io::Error::other("message exceeds 16 MiB"));
        };
        if new_len > MAX_MESSAGE {
            self.exceeded = true;
            return Err(std::io::Error::other("message exceeds 16 MiB"));
        }
        self.bytes = new_len;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_size_bounded(value: &impl Serialize) -> Result<usize> {
    let mut counter = BoundedJsonCounter {
        bytes: 0,
        exceeded: false,
    };
    if let Err(error) = serde_json::to_writer(&mut counter, value) {
        if counter.exceeded {
            return Err(Error::Protocol("message exceeds 16 MiB".into()));
        }
        return Err(Error::Json(error));
    }
    Ok(counter.bytes)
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

pub(crate) async fn write_json_with_budget<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &impl Serialize,
    budget: &Arc<Semaphore>,
) -> Result<()> {
    let length = serialized_size_bounded(value)?;
    let permits = u32::try_from(length.max(1))
        .map_err(|_| Error::Protocol("message exceeds IPC byte budget".into()))?;
    let _permit = budget
        .clone()
        .acquire_many_owned(permits)
        .await
        .map_err(|_| Error::Protocol("IPC byte budget closed".into()))?;
    let bytes = serialize_bounded(value)?;
    debug_assert_eq!(bytes.len(), length);
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

// Private experiment options belong to one Client/Server pair, never the process.
#[cfg(test)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum TestTransportMode {
    #[default]
    Baseline,
    Coalesced,
    NoDelay,
}

#[cfg(test)]
async fn write_coalesced<W: AsyncWrite + Unpin>(writer: &mut W, bytes: Vec<u8>) -> Result<()> {
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(&bytes);
    drop(bytes);
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
pub(crate) async fn write_json_test<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &impl Serialize,
    mode: TestTransportMode,
) -> Result<()> {
    if mode != TestTransportMode::Coalesced {
        return write_json(writer, value).await;
    }
    write_coalesced(writer, serialize_bounded(value)?).await
}

#[cfg(test)]
pub(crate) async fn write_json_with_budget_test<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &impl Serialize,
    budget: &Arc<Semaphore>,
    mode: TestTransportMode,
) -> Result<()> {
    if mode != TestTransportMode::Coalesced {
        return write_json_with_budget(writer, value, budget).await;
    }
    // Retain the original count -> permit -> serialize ordering and reservation
    // through flush. Only the two socket writes become one contiguous write.
    let length = serialized_size_bounded(value)?;
    let permits = u32::try_from(length.max(1))
        .map_err(|_| Error::Protocol("message exceeds IPC byte budget".into()))?;
    let _permit = budget
        .clone()
        .acquire_many_owned(permits)
        .await
        .map_err(|_| Error::Protocol("IPC byte budget closed".into()))?;
    let bytes = serialize_bounded(value)?;
    debug_assert_eq!(bytes.len(), length);
    write_coalesced(writer, bytes).await
}

pub(crate) async fn read_json<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<T> {
    Ok(serde_json::from_slice(&read_message(reader).await?)?)
}

pub(crate) async fn read_message<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>> {
    let length = reader.read_u32().await? as usize;
    if length > MAX_MESSAGE {
        return Err(Error::Protocol("message exceeds 16 MiB".into()));
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok(bytes)
}

pub(crate) async fn read_json_with_budget<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    budget: &Arc<Semaphore>,
) -> Result<(T, OwnedSemaphorePermit)> {
    let (bytes, permit) = read_message_with_budget(reader, budget).await?;
    Ok((serde_json::from_slice(&bytes)?, permit))
}

pub(crate) async fn read_message_with_budget<R: AsyncRead + Unpin>(
    reader: &mut R,
    budget: &Arc<Semaphore>,
) -> Result<(Vec<u8>, OwnedSemaphorePermit)> {
    read_message_with_prefix_limit(reader, budget, None).await
}

/// Apply an additional local protocol bound before allocating or reading its
/// body. Generic requests keep the existing 16 MiB limit.
pub(crate) async fn read_message_with_prefix_limit<R: AsyncRead + Unpin>(
    reader: &mut R,
    budget: &Arc<Semaphore>,
    prefix_limit: Option<(&[u8; 4], usize)>,
) -> Result<(Vec<u8>, OwnedSemaphorePermit)> {
    let length = reader.read_u32().await? as usize;
    if length > MAX_MESSAGE {
        return Err(Error::Protocol("message exceeds 16 MiB".into()));
    }
    let mut prefix = [0; 4];
    let prefix_len = if prefix_limit.is_some() {
        length.min(prefix.len())
    } else {
        0
    };
    if prefix_len != 0 {
        reader.read_exact(&mut prefix[..prefix_len]).await?;
    }
    if let Some((magic, max)) = prefix_limit
        && prefix_len == prefix.len()
        && prefix == *magic
        && length > max
    {
        return Err(Error::Protocol(
            "compact guarded request exceeds frame limit".into(),
        ));
    }
    let permits = u32::try_from(length.max(1))
        .map_err(|_| Error::Protocol("message exceeds IPC byte budget".into()))?;
    let permit = budget
        .clone()
        .acquire_many_owned(permits)
        .await
        .map_err(|_| Error::Protocol("IPC byte budget closed".into()))?;
    let mut bytes = vec![0; length];
    bytes[..prefix_len].copy_from_slice(&prefix[..prefix_len]);
    reader.read_exact(&mut bytes[prefix_len..]).await?;
    Ok((bytes, permit))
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
        assert_eq!(
            serialize_bounded(&value).unwrap(),
            serde_json::to_vec(&value).unwrap()
        );
    }

    #[tokio::test]
    async fn budgeted_read_retains_frame_bytes_until_the_request_is_released() {
        let value = vec!["one", "two", "three"];
        let json = serde_json::to_vec(&value).unwrap();
        let mut frame = Vec::with_capacity(4 + json.len());
        frame.extend_from_slice(&(json.len() as u32).to_be_bytes());
        frame.extend_from_slice(&json);
        let mut input = frame.as_slice();
        let budget = Arc::new(Semaphore::new(json.len()));

        let (decoded, permit): (Vec<String>, _) =
            read_json_with_budget(&mut input, &budget).await.unwrap();
        assert_eq!(decoded, value);
        assert_eq!(budget.available_permits(), 0);
        drop(permit);
        assert_eq!(budget.available_permits(), json.len());
    }
}
