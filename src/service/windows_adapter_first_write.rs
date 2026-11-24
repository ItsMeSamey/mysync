use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{io::AsyncWrite, sync::watch, time::Instant};
/// Serializes each nonblocking pipe write poll with the local stop notification.
/// A submitted OS write may complete after stop; `attempted` preserves that debt.
pub(super) struct FirstCommandWriter<'a, W> {
    pub(super) stream: &'a mut W,
    pub(super) stop: watch::Receiver<bool>,
    pub(super) deadline: Instant,
    pub(super) attempted: bool,
    pub(super) before_poll: &'a (dyn Fn() -> io::Result<()> + Sync),
    pub(super) on_submit: &'a (dyn Fn() + Sync),
}
impl<W: AsyncWrite + Unpin> AsyncWrite for FirstCommandWriter<'_, W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.stop.has_changed().is_err() || Instant::now() >= this.deadline {
            return Poll::Ready(Err(io::ErrorKind::Interrupted.into()));
        }
        if let Err(e) = (this.before_poll)() {
            return Poll::Ready(Err(e));
        }
        let status = this.stop.borrow();
        if *status {
            return Poll::Ready(Err(io::ErrorKind::Interrupted.into()));
        }
        this.attempted = true;
        (this.on_submit)();
        let out = Pin::new(&mut *this.stream).poll_write(cx, bytes);
        drop(status);
        out
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().stream).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().stream).poll_shutdown(cx)
    }
}
pub(super) async fn while_live<T>(
    deadline: Instant,
    mut stopped: watch::Receiver<bool>,
    work: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::select! {biased;
        _=stopped.wait_for(|v|*v)=>Err(io::ErrorKind::Interrupted.into()),
        _=tokio::time::sleep_until(deadline)=>Err(io::ErrorKind::TimedOut.into()),
        result=work=>result,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[tokio::test]
    async fn stop_before_first_write_or_midframe_prevents_a_complete_prepare() {
        for midframe in [false, true] {
            let (mut transport, mut peer) = tokio::io::duplex(1);
            let (stop, signal) = watch::channel(false);
            let deadline = Instant::now() + std::time::Duration::from_secs(1);
            let mut guard = FirstCommandWriter {
                stream: &mut transport,
                stop: signal.clone(),
                deadline,
                attempted: false,
                before_poll: &|| Ok(()),
                on_submit: &|| {},
            };
            if !midframe {
                stop.send_replace(true);
            }
            {
                let work = while_live(deadline, signal, guard.write_all(b"prepare"));
                tokio::pin!(work);
                if midframe {
                    std::future::poll_fn(|cx| {
                        assert!(work.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                    stop.send_replace(true);
                }
                assert_eq!(work.await.unwrap_err().kind(), io::ErrorKind::Interrupted);
            }
            assert_eq!(guard.attempted, midframe);
            drop(guard);
            drop(transport);
            let mut bytes = Vec::new();
            peer.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, if midframe { &b"p"[..] } else { &b""[..] });
        }
    }
}
