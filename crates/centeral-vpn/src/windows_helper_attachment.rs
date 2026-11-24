//! Single-use initial exchange only. Accepting Hello does not mean any socket,
//! adapter, routes or DNS have been prepared.
use centeral_sdk::underlay::{
    HandoffTicket, LeaseBinding,
    wire::{
        Accepted, CONTROL_MAGIC, ControlPacket, Hello, MAX_CONTROL_BYTES, decode_control,
        encode_control,
    },
};
use std::{future::Future, io};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Windows helper handoff rejected",
    )
}
async fn packet(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<ControlPacket> {
    let mut header = [0u8; 8];
    stream.read_exact(&mut header).await?;
    let len = usize::from(u16::from_be_bytes([header[6], header[7]]));
    if header[..6] != CONTROL_MAGIC || !(1..=MAX_CONTROL_BYTES).contains(&len) {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(8 + len);
    bytes.extend_from_slice(&header);
    bytes.resize(8 + len, 0);
    stream.read_exact(&mut bytes[8..]).await?;
    decode_control(&bytes).map_err(io::Error::other)
}
async fn send(stream: &mut (impl AsyncWrite + Unpin), message: ControlPacket) -> io::Result<()> {
    stream
        .write_all(&encode_control(&message).map_err(io::Error::other)?)
        .await?;
    stream.flush().await
}

use tokio::{sync::watch, time::Instant};
fn window_open(deadline: Instant, stop: &watch::Receiver<bool>) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    if *stop.borrow() || stop.has_changed().is_err() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}
async fn within_operation<T>(
    deadline: Instant,
    mut stop: watch::Receiver<bool>,
    work: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    window_open(deadline, &stop)?;
    let value = tokio::select! {biased;
        _=stop.wait_for(|value|*value)=>Err(io::ErrorKind::Interrupted.into()),
        _=tokio::time::sleep_until(deadline)=>Err(io::ErrorKind::TimedOut.into()),
        value=work=>value,
    }?;
    window_open(deadline, &stop)?;
    Ok(value)
}

trait ObservedPeer: Sized {
    fn stream(&mut self) -> impl AsyncRead + AsyncWrite + Unpin + '_;
    fn revalidate(&self) -> io::Result<()>;
}

/// Consumes the operation's single original candidate. A cancelled read, partial
/// write or rejection drops that exact connection and its process pin. The owner
/// must retain independent cleanup for native effects (none are started here).
async fn accept_hello<P: ObservedPeer>(
    mut peer: P,
    expected: &LeaseBinding,
    ticket: &HandoffTicket,
    before_write: impl FnOnce() -> io::Result<()>,
) -> io::Result<P> {
    peer.revalidate()?;
    let ControlPacket::Hello(hello) = packet(&mut peer.stream()).await? else {
        return Err(invalid());
    };
    let different = hello
        .ticket
        .0
        .iter()
        .zip(ticket.0)
        .fold(0u8, |a, (x, y)| a | (x ^ y));
    if &hello.binding != expected || different != 0 {
        return Err(invalid());
    }
    peer.revalidate()?;
    before_write()?;
    send(
        &mut peer.stream(),
        ControlPacket::Accepted(Accepted {
            binding: expected.clone(),
        }),
    )
    .await?;
    peer.revalidate()?;
    Ok(peer)
}
async fn send_hello<P: ObservedPeer>(
    mut peer: P,
    hello: Hello,
    before_write: impl FnOnce() -> io::Result<()>,
) -> io::Result<P> {
    peer.revalidate()?;
    let binding = hello.binding.clone();
    before_write()?;
    send(&mut peer.stream(), ControlPacket::Hello(hello)).await?;
    let ControlPacket::Accepted(accepted) = packet(&mut peer.stream()).await? else {
        return Err(invalid());
    };
    if accepted.binding != binding {
        return Err(invalid());
    };
    peer.revalidate()?;
    Ok(peer)
}

#[cfg(windows)]
mod native {
    use super::*;
    use centeral_vpn_windows_peer::{
        ConnectedHelper, ConnectedProvider, PendingPipe, PipeName, ProcessIdentity,
    };
    impl ObservedPeer for ConnectedHelper {
        fn stream(&mut self) -> impl AsyncRead + AsyncWrite + Unpin + '_ {
            self.channel()
        }
        fn revalidate(&self) -> io::Result<()> {
            ConnectedHelper::revalidate(self)
        }
    }
    impl ObservedPeer for ConnectedProvider {
        fn stream(&mut self) -> impl AsyncRead + AsyncWrite + Unpin + '_ {
            self.channel()
        }
        fn revalidate(&self) -> io::Result<()> {
            ConnectedProvider::revalidate(self)
        }
    }
    pub struct PendingWindowsAttachment {
        deadline: Instant,
        stopped: watch::Receiver<bool>,
        pipe: PendingPipe,
        binding: LeaseBinding,
        ticket: HandoffTicket,
    }
    impl PendingWindowsAttachment {
        /// Called by a Provider owner after validating the existing original SDK
        /// operation and binding its GUI-consented, still-retained helper child.
        pub fn bind(
            binding: LeaseBinding,
            ticket: HandoffTicket,
            child: &ProcessIdentity,
            deadline: Instant,
            stopped: watch::Receiver<bool>,
        ) -> io::Result<Self> {
            window_open(deadline, &stopped)?;
            if !binding.is_valid() {
                return Err(invalid());
            }
            let pipe = PendingPipe::create(child)?;
            window_open(deadline, &stopped)?;
            Ok(Self {
                pipe,
                stopped,
                deadline,
                binding,
                ticket,
            })
        }
        pub fn name(&self) -> &PipeName {
            self.pipe.name()
        }
        pub async fn accept(
            self,
            original_current: impl FnOnce() -> io::Result<()>,
        ) -> io::Result<ConnectedHelper> {
            within_operation(self.deadline, self.stopped.clone(), async move {
                let peer = self.pipe.connect().await?;
                accept_hello(peer, &self.binding, &self.ticket, || {
                    window_open(self.deadline, &self.stopped)?;
                    original_current()
                })
                .await
            })
            .await
        }
    }
    pub async fn attach_to_provider(
        name: &PipeName,
        provider: &ProcessIdentity,
        hello: Hello,
        deadline: Instant,
        stopped: watch::Receiver<bool>,
    ) -> io::Result<ConnectedProvider> {
        if !hello.binding.is_valid() {
            return Err(invalid());
        }
        within_operation(deadline, stopped.clone(), async move {
            send_hello(ConnectedProvider::connect(name, provider)?, hello, || {
                window_open(deadline, &stopped)
            })
            .await
        })
        .await
    }
}
#[cfg(windows)]
pub use native::{PendingWindowsAttachment, attach_to_provider};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::io::{DuplexStream, duplex};
    struct TestPeer {
        wire: DuplexStream,
        live: Arc<AtomicBool>,
    }
    impl ObservedPeer for TestPeer {
        fn stream(&mut self) -> impl AsyncRead + AsyncWrite + Unpin + '_ {
            &mut self.wire
        }
        fn revalidate(&self) -> io::Result<()> {
            if self.live.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(invalid())
            }
        }
    }
    fn fixture() -> (TestPeer, TestPeer, LeaseBinding) {
        let (a, b) = duplex(8192);
        let peer = |wire| TestPeer {
            wire,
            live: Arc::new(true.into()),
        };
        (
            peer(a),
            peer(b),
            LeaseBinding {
                provider_instance_id: "provider".into(),
                provider_generation: 2,
                account_id: "account".into(),
                session_id: "session".into(),
                owner_app_id: "vpn-test".into(),
                peer_account_id: "remote".into(),
                peer_id: "device".into(),
                operation_id: centeral_sdk::protocol::SessionOperationId {
                    namespace: "0123456789abcdef0123456789abcdef".into(),
                    sequence: 7,
                },
                lease_id: "lease".into(),
                underlay_epoch: 9,
                config_digest: "ab".repeat(32),
            },
        )
    }
    #[tokio::test]
    async fn exact_hello_and_accepted_return_same_owned_channels() {
        let (a, b, binding) = fixture();
        let ticket = HandoffTicket([9; 32]);
        let hello = Hello {
            binding: binding.clone(),
            ticket: ticket.clone(),
        };
        let (a, b) = tokio::join!(
            accept_hello(a, &binding, &ticket, || Ok(())),
            send_hello(b, hello, || Ok(()))
        );
        let mut a = a.unwrap();
        let mut b = b.unwrap();
        a.wire.write_all(b"a").await.unwrap();
        assert_eq!(b.wire.read_u8().await.unwrap(), b'a');
    }
    #[tokio::test]
    async fn retired_original_prevents_accepted_for_matching_live_helper() {
        let (provider, mut helper, binding) = fixture();
        let ticket = HandoffTicket([9; 32]);
        send(
            &mut helper.wire,
            ControlPacket::Hello(Hello {
                binding: binding.clone(),
                ticket: ticket.clone(),
            }),
        )
        .await
        .unwrap();
        let rejected = accept_hello(provider, &binding, &ticket, || {
            Err(io::ErrorKind::Interrupted.into())
        })
        .await;
        assert_eq!(rejected.err().unwrap().kind(), io::ErrorKind::Interrupted);
        assert_eq!(helper.wire.read(&mut [0u8; 1]).await.unwrap(), 0);
    }
    #[tokio::test]
    async fn foreign_ticket_or_binding_returns_no_accepted() {
        for mismatch in [true, false] {
            let (a, mut b, binding) = fixture();
            let mut presented = binding.clone();
            if !mismatch {
                presented.underlay_epoch += 1;
            }
            let ticket = HandoffTicket([9; 32]);
            let hello = Hello {
                binding: presented,
                ticket: if mismatch {
                    HandoffTicket([8; 32])
                } else {
                    ticket.clone()
                },
            };
            send(&mut b.wire, ControlPacket::Hello(hello))
                .await
                .unwrap();
            assert!(accept_hello(a, &binding, &ticket, || Ok(())).await.is_err());
            assert_eq!(b.wire.read(&mut [0u8; 1]).await.unwrap(), 0);
        }
    }
    #[tokio::test]
    async fn owner_loss_during_partial_hello_prevents_accepted() {
        let (a, mut b, binding) = fixture();
        let live = a.live.clone();
        let ticket = HandoffTicket([9; 32]);
        let frame = encode_control(&ControlPacket::Hello(Hello {
            binding: binding.clone(),
            ticket: ticket.clone(),
        }))
        .unwrap();
        b.wire.write_all(&frame[..8]).await.unwrap();
        let mut pending = Box::pin(accept_hello(a, &binding, &ticket, || Ok(())));
        std::future::poll_fn(|cx| {
            assert!(pending.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        live.store(false, Ordering::Release);
        b.wire.write_all(&frame[8..]).await.unwrap();
        assert!(pending.await.is_err());
        assert_eq!(b.wire.read(&mut [0u8; 1]).await.unwrap(), 0);
    }
}

#[cfg(test)]
#[tokio::test]
async fn stopped_or_expired_attach_drops_original_partial_channel() {
    let (mut writer, reader) = tokio::io::duplex(8);
    let (stop, stopped) = watch::channel(false);
    let work = async move {
        let mut reader = reader;
        let mut header = [0u8; 8];
        reader.read_exact(&mut header).await.map(|_| ())
    };
    let mut wait = Box::pin(within_operation(
        Instant::now() + std::time::Duration::from_secs(60),
        stopped,
        work,
    ));
    writer.write_all(&[1]).await.unwrap();
    std::future::poll_fn(|cx| {
        assert!(wait.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    stop.send_replace(true);
    assert_eq!(wait.await.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(writer.read(&mut [0; 1]).await.unwrap(), 0);
    let (_owner, live) = watch::channel(false);
    let expired: io::Result<()> = within_operation(Instant::now(), live, async {
        panic!("expired operation entered")
    })
    .await;
    assert_eq!(expired.unwrap_err().kind(), io::ErrorKind::TimedOut);
}

#[cfg(windows)]
pub use centeral_vpn_windows_peer::{ConnectedHelper, PipeName, ProcessIdentity};

#[cfg(windows)]
pub fn current_process_stamp() -> io::Result<centeral_sdk::underlay::WindowsProcessStamp> {
    let observed = ProcessIdentity::current()?;
    let (pid, creation_filetime, sid) = observed.parts();
    Ok(centeral_sdk::underlay::WindowsProcessStamp {
        pid,
        creation_filetime,
        user_sid: sid.to_vec(),
    })
}
#[cfg(windows)]
pub fn from_sdk_stamp(claim: &centeral_sdk::underlay::WindowsProcessStamp) -> ProcessIdentity {
    ProcessIdentity::from_claim(claim.pid, claim.creation_filetime, claim.user_sid.clone())
}
#[cfg(windows)]
pub fn to_sdk_pipe(name: &PipeName) -> centeral_sdk::underlay::WindowsPipeName {
    centeral_sdk::underlay::WindowsPipeName {
        nonce: name.nonce(),
    }
}
#[cfg(windows)]
pub fn from_sdk_pipe(name: &centeral_sdk::underlay::WindowsPipeName) -> PipeName {
    PipeName::from_nonce(name.nonce)
}
#[cfg(test)]
#[tokio::test]
async fn pending_handshake_expires_without_a_stop() {
    let (_owner, live) = watch::channel(false);
    let result: io::Result<()> = within_operation(
        Instant::now() + std::time::Duration::from_millis(10),
        live,
        std::future::pending(),
    )
    .await;
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
}

#[cfg(windows)]
#[path = "windows_adapter_stage.rs"]
mod adapter_stage;
#[cfg(windows)]
pub use adapter_stage::{ProvisioningConsent, WindowsAdapterStage, attach_adapter_to_provider};

#[cfg(windows)]
#[doc(hidden)]
pub use centeral_vpn_windows_adapter::{
    ElevatedAdapterProcess, installed_adapter_helper_path, launch_elevated_adapter_helper,
    verify_installed_adapter_helper,
};
