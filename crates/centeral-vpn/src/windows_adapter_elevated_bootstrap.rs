//! One-shot elevation bootstrap. The command line identifies a rendezvous and
//! names the original process to pin. Startup capabilities travel only over
//! the kernel-correlated, package-verified original pipe.
#![forbid(unsafe_code)]

use crate::windows_adapter_startup::WindowsAdapterStartup;
use centeral_sdk::underlay::WindowsProcessStamp;
use std::{fmt::Write as _, io};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[path = "windows_dns_recovery_bootstrap.rs"]
mod dns_recovery;
pub use dns_recovery::{WindowsDnsRecoveryOutcome, WindowsDnsRecoveryStartup};

const MODE: &str = "--adapter-elevated-bootstrap=";
const DNS_RECOVERY_MODE: &str = "--dns-recovery-elevated-bootstrap=";

pub fn is_elevated_dns_recovery_argument(argument: &str) -> bool {
    argument.starts_with(DNS_RECOVERY_MODE)
}
const ACK: [u8; 8] = *b"CVBA\x01\x00\x00\x00";

struct Offer {
    nonce: [u8; 32],
    provider: WindowsProcessStamp,
}

impl Offer {
    fn argument(&self) -> String {
        self.argument_for_mode(MODE)
    }

    fn argument_for_mode(&self, mode: &str) -> String {
        let mut argument = String::from(mode);
        push_hex(&mut argument, &self.nonce);
        push_hex(&mut argument, &self.provider.pid.to_be_bytes());
        push_hex(
            &mut argument,
            &self.provider.creation_filetime.to_be_bytes(),
        );
        push_hex(&mut argument, &self.provider.user_sid);
        argument
    }

    fn parse(argument: &str) -> io::Result<Self> {
        Self::parse_for_mode(argument, MODE)
    }

    fn parse_for_mode(argument: &str, mode: &str) -> io::Result<Self> {
        const PREFIX_BYTES: usize = (32 + 4 + 8) * 2;
        let data = argument.strip_prefix(mode).ok_or_else(rejected)?.as_bytes();
        if !((PREFIX_BYTES + 16)..=(PREFIX_BYTES + 136)).contains(&data.len())
            || data.len() % 2 != 0
        {
            return Err(rejected());
        }
        let bytes = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let nibble = |byte| match byte {
                    b'0'..=b'9' => Ok(byte - b'0'),
                    b'a'..=b'f' => Ok(byte - b'a' + 10),
                    _ => Err(rejected()),
                };
                Ok((nibble(pair[0])? << 4) | nibble(pair[1])?)
            })
            .collect::<io::Result<Vec<_>>>()?;
        let nonce = bytes[..32].try_into().map_err(|_| rejected())?;
        let provider = WindowsProcessStamp {
            pid: u32::from_be_bytes(bytes[32..36].try_into().map_err(|_| rejected())?),
            creation_filetime: u64::from_be_bytes(
                bytes[36..44].try_into().map_err(|_| rejected())?,
            ),
            user_sid: bytes[44..].to_vec(),
        };
        if nonce == [0; 32] || !provider.is_well_formed() {
            return Err(rejected());
        }
        Ok(Self { nonce, provider })
    }

    fn check_startup(&self, startup: &WindowsAdapterStartup) -> io::Result<()> {
        if startup.provider != self.provider || startup.pipe.nonce == self.nonce {
            return Err(rejected());
        }
        startup.deadlines()?;
        Ok(())
    }
}

fn push_hex(argument: &mut String, bytes: &[u8]) {
    for byte in bytes {
        write!(argument, "{byte:02x}").expect("String write is infallible");
    }
}

fn rejected() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "original elevated bootstrap rejected",
    )
}

async fn send_startup(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    offer: &Offer,
    startup: &WindowsAdapterStartup,
    check_original_child: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    offer.check_startup(startup)?;
    let bytes = startup.encode()?;
    check_original_child()?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    let mut ack = [0u8; ACK.len()];
    stream.read_exact(&mut ack).await?;
    if ack != ACK {
        return Err(rejected());
    }
    check_original_child()
}

async fn receive_startup(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    offer: &Offer,
    check_original_provider: impl Fn() -> io::Result<()>,
) -> io::Result<WindowsAdapterStartup> {
    check_original_provider()?;
    let startup = WindowsAdapterStartup::read_async(stream).await?;
    check_original_provider()?;
    offer.check_startup(&startup)?;
    stream.write_all(&ACK).await?;
    stream.flush().await?;
    check_original_provider()?;
    Ok(startup)
}

#[cfg(windows)]
mod native {
    use super::*;
    use crate::windows_helper_attachment::{current_process_stamp, from_sdk_stamp};
    use centeral_vpn_windows_adapter::{
        ask_ipv4_dns_recovery, installed_adapter_helper_path,
        verify_current_installed_adapter_helper, verify_current_installed_adapter_provider,
        verify_installed_adapter_helper, verify_installed_adapter_provider,
        windows_nrpt::WindowsNrpt,
    };
    use centeral_vpn_windows_peer::{
        ConnectedProvider, PendingPipe, PinnedProcess, PipeName, ProcessIdentity,
        ProviderRecoveryPipeProbe, current_process_is_elevated, process_is_elevated,
    };
    use std::{
        ffi::OsString,
        os::windows::{ffi::OsStringExt, io::BorrowedHandle},
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };
    use tokio::time::{Instant, sleep, timeout_at};

    const CHILD_WAIT: Duration = Duration::from_secs(120);
    const RENDEZVOUS_POLL: Duration = Duration::from_millis(25);
    const DNS_RESULT_WAIT: Duration = Duration::from_secs(10);

    /// Created once by the package's original in-process Provider before runas.
    #[must_use = "retain the exact bootstrap while launching the approved helper"]
    pub struct PendingElevatedBootstrap(Offer);

    impl PendingElevatedBootstrap {
        pub fn new() -> io::Result<Self> {
            verify_current_installed_adapter_provider()?;
            let provider = current_process_stamp()?;
            let mut nonce = [0; 32];
            getrandom::fill(&mut nonce).map_err(io::Error::other)?;
            if nonce == [0; 32] || !provider.is_well_formed() {
                return Err(rejected());
            }
            Ok(Self(Offer { nonce, provider }))
        }

        /// This bounded argument carries no startup record, lease, or ticket.
        pub fn argument(&self) -> String {
            self.0.argument()
        }

        /// The caller parks the exact retained launch before polling delivery.
        /// No replacement pipe or child is accepted on cancellation or failure.
        pub async fn deliver(
            self,
            child: BorrowedHandle<'_>,
            expected_helper: &Path,
            startup: &WindowsAdapterStartup,
            deadline: Instant,
        ) -> io::Result<()> {
            self.0.check_startup(startup)?;
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let pipe = self.original_child_pipe(child, expected_helper)?;
            timeout_at(deadline, async {
                let mut child = pipe.connect().await?;
                let (mut channel, check) = child.control_parts()?;
                send_startup(&mut channel, &self.0, startup, check).await
            })
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
        }

        pub fn dns_recovery_argument(&self) -> String {
            self.0.argument_for_mode(DNS_RECOVERY_MODE)
        }

        /// Deliver profile recovery to the exact elevated child retained by
        /// the caller, then wait for its authenticated outcome. Child exit or a
        /// partial exchange leaves the result unknown.
        pub async fn deliver_dns_recovery(
            self,
            child: BorrowedHandle<'_>,
            expected_helper: &Path,
            startup: &WindowsDnsRecoveryStartup,
            deadline: Instant,
            authorize_original_dispatch: impl Fn() -> io::Result<()>,
        ) -> io::Result<WindowsDnsRecoveryOutcome> {
            let input_deadline = startup.deadline()?;
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let pipe = self.original_child_pipe(child, expected_helper)?;
            let mut child = timeout_at(deadline.min(input_deadline), pipe.connect())
                .await
                .map_err(|_| io::ErrorKind::TimedOut)??;
            let (mut channel, check) = child.control_parts()?;
            timeout_at(
                deadline,
                dns_recovery::send_recovery(
                    &mut channel,
                    startup,
                    check,
                    authorize_original_dispatch,
                ),
            )
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
        }

        fn original_child_pipe(
            &self,
            child: BorrowedHandle<'_>,
            expected_helper: &Path,
        ) -> io::Result<PendingPipe> {
            if installed_adapter_helper_path()?.as_path() != expected_helper
                || !process_is_elevated(child)?
            {
                return Err(rejected());
            }
            verify_installed_adapter_helper(child)?;
            if ProcessIdentity::observe(child)?.parts().2 != self.0.provider.user_sid.as_slice() {
                return Err(rejected());
            }
            PendingPipe::create_for_original(PipeName::from_nonce(self.0.nonce), child)
        }
    }

    /// The pre-existing ordinary launcher is admitted only on a non-elevated
    /// installed helper. Call before opening inherited stdin.
    pub fn verify_ordinary_bootstrap_process() -> io::Result<()> {
        verify_current_installed_adapter_helper()?;
        if current_process_is_elevated()? {
            return Err(rejected());
        }
        Ok(())
    }

    /// Adapter startup uses its own mode. Verify the exact original pipe server
    /// package and image before consuming any capability bytes.
    pub async fn accept_elevated_bootstrap(argument: &str) -> io::Result<WindowsAdapterStartup> {
        let offer = Offer::parse(argument)?;
        let deadline = Instant::now() + CHILD_WAIT;
        let mut provider = connect_original(&offer, deadline, false).await?;
        let (mut channel, check) = provider.control_parts()?;
        timeout_at(deadline, receive_startup(&mut channel, &offer, check))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
    }

    /// DNS-only mode has no inherited stdin, VPN Hello, route, or session.
    pub async fn accept_elevated_dns_recovery(
        argument: &str,
    ) -> io::Result<WindowsDnsRecoveryOutcome> {
        let offer = Offer::parse_for_mode(argument, DNS_RECOVERY_MODE)?;
        let deadline = Instant::now() + CHILD_WAIT;
        let mut provider = connect_original(&offer, deadline, true).await?;
        let pipe_probe = Arc::new(provider.recovery_pipe_probe()?);
        let (mut channel, check) = provider.control_parts()?;
        check()?;
        let startup = timeout_at(deadline, dns_recovery::receive_startup(&mut channel))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
        check()?;
        let admission_deadline = deadline.min(startup.deadline()?);
        let startup = Arc::new(startup);
        let withdrawn = Arc::new(AtomicBool::new(false));
        let scope = Arc::clone(&startup);
        let review_withdrawn = Arc::clone(&withdrawn);
        let review_pipe = Arc::clone(&pipe_probe);
        let path = dns_recovery::await_original_worker(&mut channel, &withdrawn, async move {
            tokio::task::spawn_blocking(move || {
                review_dns_profile(&scope, || {
                    recovery_current(&scope, admission_deadline, &review_withdrawn, &review_pipe)
                })
            })
            .await
            .map_err(io::Error::other)?
        })
        .await?;
        let outcome = if let Some(path) = path {
            // A late Yes cannot stand for current Provider authority. The
            // single original runtime must reauthorize on this exact pipe.
            timeout_at(
                admission_deadline,
                dns_recovery::wait_for_commit(&mut channel, &check),
            )
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
            if !recovery_current(&startup, admission_deadline, &withdrawn, &pipe_probe) {
                return Err(rejected());
            }
            let work_withdrawn = Arc::clone(&withdrawn);
            let scope = Arc::clone(&startup);
            let sid = offer.provider.user_sid;
            let work_pipe = Arc::clone(&pipe_probe);
            dns_recovery::await_original_worker(&mut channel, &withdrawn, async move {
                tokio::task::spawn_blocking(move || {
                    let current = || {
                        recovery_current(&scope, admission_deadline, &work_withdrawn, &work_pipe)
                    };
                    let original = (scope.volume_serial, scope.file_id);
                    // The native owner re-pins the scope. It calls current
                    // again immediately before releasing the destructive work.
                    Ok(
                        match WindowsNrpt::recover_local_profile(
                            &path,
                            original,
                            &sid,
                            &scope.account,
                            &scope.app,
                            current,
                        ) {
                            Ok(()) => WindowsDnsRecoveryOutcome::Reconciled,
                            Err(_) => WindowsDnsRecoveryOutcome::Pending,
                        },
                    )
                })
                .await
                .map_err(io::Error::other)?
            })
            .await?
        } else {
            WindowsDnsRecoveryOutcome::Declined
        };
        // Cleanup result delivery has its own bound and does not extend the
        // user's permission to start native recovery.
        timeout_at(
            Instant::now() + DNS_RESULT_WAIT,
            dns_recovery::send_outcome(&mut channel, outcome, check),
        )
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??;
        Ok(outcome)
    }

    fn recovery_current(
        scope: &WindowsDnsRecoveryStartup,
        deadline: Instant,
        withdrawn: &AtomicBool,
        pipe: &ProviderRecoveryPipeProbe,
    ) -> bool {
        !withdrawn.load(Ordering::Acquire)
            && pipe.check_quiet().is_ok()
            && !withdrawn.load(Ordering::Acquire)
            && Instant::now() < deadline
            && scope.deadline().is_ok()
    }

    fn review_dns_profile(
        startup: &WindowsDnsRecoveryStartup,
        current: impl Fn() -> bool,
    ) -> io::Result<Option<PathBuf>> {
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let path = PathBuf::from(OsString::from_wide(&startup.path));
        let expected = (startup.volume_serial, startup.file_id);
        if !path.is_absolute() || WindowsNrpt::profile_identity(&path)? != expected {
            return Err(rejected());
        }
        let approved = ask_ipv4_dns_recovery(&current)?;
        if !current() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(approved.then_some(path))
    }

    async fn connect_original(
        offer: &Offer,
        deadline: Instant,
        recovery: bool,
    ) -> io::Result<ConnectedProvider> {
        verify_current_installed_adapter_helper()?;
        if !current_process_is_elevated()?
            || current_process_stamp()?.user_sid != offer.provider.user_sid
        {
            return Err(rejected());
        }
        let original = PinnedProcess::open(&from_sdk_stamp(&offer.provider))?;
        let name = PipeName::from_nonce(offer.nonce);
        timeout_at(deadline, async {
            loop {
                let connected = if recovery {
                    ConnectedProvider::connect_pinned_recovery(&name, &original)
                } else {
                    ConnectedProvider::connect_pinned(&name, &original)
                };
                match connected {
                    Ok(provider) => {
                        provider.verify_original_process(verify_installed_adapter_provider)?;
                        return Ok(provider);
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        original.check_live()?;
                        sleep(RENDEZVOUS_POLL).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
    }
}

#[cfg(windows)]
pub use native::{
    PendingElevatedBootstrap, accept_elevated_bootstrap, accept_elevated_dns_recovery,
    verify_ordinary_bootstrap_process,
};

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::{
        protocol::SessionOperationId,
        underlay::{HandoffTicket, LeaseBinding, WindowsPipeName, wire::Hello},
    };
    use std::cell::Cell;

    #[test]
    fn elevated_dns_recovery_and_adapter_arguments_are_disjoint() {
        let (offer, _) = fixture();
        let recovery = offer.argument_for_mode(DNS_RECOVERY_MODE);
        assert!(is_elevated_dns_recovery_argument(&recovery));
        assert!(Offer::parse(&recovery).is_err());
        assert!(Offer::parse_for_mode(&offer.argument(), DNS_RECOVERY_MODE).is_err());
        let decoded = Offer::parse_for_mode(&recovery, DNS_RECOVERY_MODE).unwrap();
        assert_eq!(decoded.nonce, offer.nonce);
        assert_eq!(decoded.provider, offer.provider);
    }

    fn fixture() -> (Offer, WindowsAdapterStartup) {
        let provider = WindowsProcessStamp {
            pid: 412,
            creation_filetime: 291,
            user_sid: vec![1, 1, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0],
        };
        let binding = LeaseBinding {
            provider_instance_id: "bootstrap-origin".into(),
            provider_generation: 2,
            account_id: "account".into(),
            session_id: "retained-session".into(),
            owner_app_id: "vpn".into(),
            peer_account_id: "peer-account".into(),
            peer_id: "peer-device".into(),
            operation_id: SessionOperationId {
                namespace: "0123456789abcdef0123456789abcdef".into(),
                sequence: 3,
            },
            lease_id: "private-lease-marker".into(),
            underlay_epoch: 4,
            config_digest: "ab".repeat(32),
        };
        let now = crate::windows_adapter_startup::unix_ms().unwrap();
        (
            Offer {
                nonce: [33; 32],
                provider: provider.clone(),
            },
            WindowsAdapterStartup {
                provider,
                pipe: WindowsPipeName { nonce: [2; 32] },
                hello: Hello {
                    binding,
                    ticket: HandoffTicket([39; 32]),
                },
                attach_by_unix_ms: now + 30_000,
                lease_expires_at_unix_seconds: now / 1000 + 60,
            },
        )
    }

    #[test]
    fn command_line_is_bounded_and_carries_only_public_rendezvous() {
        let (offer, startup) = fixture();
        let argument = offer.argument();
        let parsed = Offer::parse(&argument).unwrap();
        assert_eq!(parsed.nonce, offer.nonce);
        assert_eq!(parsed.provider, offer.provider);
        assert!(!argument.contains(&startup.hello.binding.lease_id));
        assert!(!argument.contains(&"27".repeat(32)));
        for malformed in [
            format!("{argument}00"),
            format!(" {argument}"),
            format!("{MODE}{}", "00".repeat(100)),
            "--ordinary-stdin".into(),
        ] {
            assert!(Offer::parse(&malformed).is_err());
        }
    }

    #[tokio::test]
    async fn startup_and_ack_require_both_original_peer_checks() {
        let (offer, startup) = fixture();
        let (mut parent, mut child) = tokio::io::duplex(64);
        let parent_checks = Cell::new(0);
        let child_checks = Cell::new(0);
        let (sent, received) = tokio::join!(
            send_startup(&mut parent, &offer, &startup, || {
                parent_checks.set(parent_checks.get() + 1);
                Ok(())
            }),
            receive_startup(&mut child, &offer, || {
                child_checks.set(child_checks.get() + 1);
                Ok(())
            })
        );
        sent.unwrap();
        assert_eq!(received.unwrap().hello, startup.hello);
        assert_eq!(parent_checks.get(), 2);
        assert_eq!(child_checks.get(), 3);
    }

    #[tokio::test]
    async fn rejected_child_never_gets_bytes_and_rejected_provider_is_not_read() {
        let (offer, startup) = fixture();
        let (mut parent, mut child) = tokio::io::duplex(8192);
        assert!(
            send_startup(&mut parent, &offer, &startup, || Err(rejected()))
                .await
                .is_err()
        );
        drop(parent);
        let mut emitted = Vec::new();
        child.read_to_end(&mut emitted).await.unwrap();
        assert!(emitted.is_empty());
        let (mut parent, mut child) = tokio::io::duplex(8192);
        let expected = startup.encode().unwrap();
        parent.write_all(&expected).await.unwrap();
        drop(parent);
        assert!(
            receive_startup(&mut child, &offer, || Err(rejected()))
                .await
                .is_err()
        );
        child.read_to_end(&mut emitted).await.unwrap();
        assert_eq!(emitted, expected);
    }

    #[tokio::test]
    async fn foreign_generation_or_process_loss_after_read_never_returns_startup_or_ack() {
        let (offer, expected) = fixture();
        for change_provider in [true, false] {
            let mut startup =
                WindowsAdapterStartup::read(&mut expected.encode().unwrap().as_slice()).unwrap();
            if change_provider {
                startup.provider.creation_filetime += 1;
            }
            let (mut parent, mut child) = tokio::io::duplex(8192);
            parent.write_all(&startup.encode().unwrap()).await.unwrap();
            let checks = Cell::new(0);
            let received = receive_startup(&mut child, &offer, || {
                checks.set(checks.get() + 1);
                if change_provider || checks.get() == 1 {
                    Ok(())
                } else {
                    Err(rejected())
                }
            })
            .await;
            assert!(received.is_err());
            drop(child);
            let mut emitted = Vec::new();
            parent.read_to_end(&mut emitted).await.unwrap();
            assert!(emitted.is_empty());
        }
    }
}
