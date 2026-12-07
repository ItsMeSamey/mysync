//! Owned DNS sockets revalidate admission after every writable wake. A partial
//! stream write resumes from its unsent suffix. A UDP datagram is indivisible.
use std::{future::Future, io};
pub(super) enum WriteMode {
    Datagram,
    Stream,
}
pub(super) async fn send_when_writable<R: Future<Output = io::Result<()>>>(
    mut bytes: &[u8],
    mode: WriteMode,
    mut writable: impl FnMut() -> R,
    mut checked_send: impl FnMut(&[u8]) -> io::Result<usize>,
) -> io::Result<()> {
    while !bytes.is_empty() {
        writable().await?;
        match checked_send(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n)
                if n > bytes.len() || (matches!(mode, WriteMode::Datagram) && n != bytes.len()) =>
            {
                return Err(io::Error::other("incomplete DNS socket write"));
            }
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    #[tokio::test]
    async fn revocation_after_would_block_prevents_retry_and_partial_datagram_never_replays() {
        for mode in [WriteMode::Datagram, WriteMode::Stream] {
            let wakes = Cell::new(0);
            let writes = Cell::new(0);
            let result = send_when_writable(
                b"x",
                mode,
                || {
                    wakes.set(wakes.get() + 1);
                    std::future::ready(Ok(()))
                },
                |_| {
                    if wakes.get() > 1 {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    writes.set(writes.get() + 1);
                    Err(io::ErrorKind::WouldBlock.into())
                },
            )
            .await;
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert_eq!(wakes.get(), 2);
            assert_eq!(writes.get(), 1);
        }
        let mut seen = Vec::new();
        send_when_writable(
            b"abcd",
            WriteMode::Stream,
            || std::future::ready(Ok(())),
            |bytes| {
                seen.push(bytes.to_vec());
                Ok(2)
            },
        )
        .await
        .unwrap();
        assert_eq!(seen, vec![b"abcd".to_vec(), b"cd".to_vec()]);
        let n = Cell::new(0);
        assert!(
            send_when_writable(
                b"ab",
                WriteMode::Datagram,
                || std::future::ready(Ok(())),
                |_| {
                    n.set(n.get() + 1);
                    Ok(1)
                }
            )
            .await
            .is_err()
        );
        assert_eq!(n.get(), 1);
    }
}
