//! Typed local policy tests only; these do not establish network recovery.
use super::*;
use crate::secret_stream::SecretStreamError;

fn interrupted(confirmed: bool) -> OwnedSetupFailure {
    OwnedSetupFailure {
        error: HyperDhtError::SecretStream(SecretStreamError::UnexpectedEof),
        cleanup_confirmed: confirmed,
        cleanup_debt: !confirmed,
        transport_interrupted: true,
    }
}

fn observe(state: &mut FreshRetry, preferred: bool, failure: &OwnedSetupFailure) {
    state.observe_setup_failure(
        preferred,
        &Ipv4Peer {
            host: "127.0.0.1".into(),
            port: 41001,
        },
        [19; 32],
        "127.0.0.1:41002".parse().unwrap(),
        71,
        failure,
    );
}

#[tokio::test]
async fn ordinary_retry_preserves_deadline_and_rejects_prior_endpoint_and_stream() {
    let options = ConnectOpts::default();
    let mut state = FreshRetry::new(&options);
    let original_deadline = state.deadline;
    observe(&mut state, true, &interrupted(true));
    let route = state.take().expect("confirmed preferred interruption");
    assert!(state.take().is_none(), "one retry only");
    let ordinary = FreshRetry::ordinary(original_deadline, &route);
    assert_eq!(ordinary.deadline, original_deadline);
    assert!(
        ordinary.setup_deadline(true).is_none(),
        "no new preferred timer on ordinary retry"
    );
    assert!(!ordinary.permits_stream(71));
    assert!(ordinary.permits_stream(72));
    assert!(!ordinary.permits_endpoint(route.endpoint, false));
    assert!(ordinary.permits_endpoint("127.0.0.1:41003".parse().unwrap(), false));
    assert!(!ordinary.pending());
}

#[tokio::test]
async fn unconfirmed_cleanup_and_nonpreferred_paths_cannot_authorize_retry() {
    let mut uncertain = FreshRetry::new(&ConnectOpts::default());
    observe(&mut uncertain, true, &interrupted(false));
    assert!(uncertain.local_cleanup_unresolved);
    assert!(uncertain.take().is_none());
    let mut preallocation = FreshRetry::new(&ConnectOpts::default());
    let validation = OwnedSetupFailure {
        error: HyperDhtError::PeerNotFound,
        cleanup_confirmed: false,
        cleanup_debt: false,
        transport_interrupted: false,
    };
    observe(&mut preallocation, true, &validation);
    assert!(!preallocation.local_cleanup_unresolved);
    assert!(preallocation.take().is_none());
    let mut ordinary = FreshRetry::new(&ConnectOpts::default());
    observe(&mut ordinary, false, &interrupted(true));
    assert!(ordinary.take().is_none());
}

#[tokio::test]
async fn identity_policy_and_framing_errors_never_become_transport_retry() {
    let errors = [
        HyperDhtError::SecretStream(SecretStreamError::StreamIdMismatch),
        HyperDhtError::SecretStream(SecretStreamError::InvalidIdHeader {
            expected: 56,
            got: 12,
        }),
        HyperDhtError::FirewallRejected,
        HyperDhtError::RemoteVersionMismatch,
        HyperDhtError::RemoteProtocolError(99),
        HyperDhtError::Destroyed,
    ];
    for error in errors {
        assert!(!builtin_setup_interrupted(&error));
        let mut state = FreshRetry::new(&ConnectOpts::default());
        observe(&mut state, true, &interrupted(true));
        state.observe_error(&error);
        observe(&mut state, true, &interrupted(true));
        assert!(
            state.take().is_none(),
            "terminal error remains terminal: {error}"
        );
    }
}

#[tokio::test]
async fn elapsed_episode_cannot_mint_retry_after_cleanup() {
    let mut state = FreshRetry::new(&ConnectOpts::default());
    let remaining = Instant::now() + Duration::from_secs(2);
    state.deadline = Some(remaining);
    assert_eq!(
        state.setup_deadline(true),
        Some(remaining),
        "preferred setup cannot extend the remaining episode"
    );
    assert_eq!(state.deadline, Some(remaining));
    observe(&mut state, true, &interrupted(true));
    state.deadline = Some(Instant::now() - Duration::from_secs(1));
    assert!(state.take().is_none());
}

#[tokio::test]
async fn custom_constructor_and_explicit_ordinary_options_preserve_no_retry_policy() {
    let mut ordinary = ConnectOpts::default();
    ordinary.local_connection = false;
    let mut state = FreshRetry::new(&ordinary);
    assert!(state.deadline.is_none());
    observe(&mut state, true, &interrupted(true));
    assert!(state.take().is_none());
    let mut custom = ConnectOpts::default();
    custom.create_secret_stream = Some(std::sync::Arc::new(|_, _| {
        Box::pin(async { Err(HyperDhtError::Destroyed) })
    }));
    let mut state = FreshRetry::new(&custom);
    assert!(
        state.deadline.is_none(),
        "no imposed timeout on custom constructor"
    );
    observe(&mut state, true, &interrupted(true));
    assert!(state.take().is_none());
}

#[test]
fn generic_io_text_cannot_masquerade_as_interrupted_builtin_transport() {
    let ambiguous = HyperDhtError::SecretStream(SecretStreamError::Io(std::io::Error::other(
        "connection reset timeout PEER_CONNECTION_FAILED",
    )));
    assert!(!builtin_setup_interrupted(&ambiguous));
    let invalid = HyperDhtError::SecretStream(SecretStreamError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "invalid framed payload",
    )));
    assert!(!builtin_setup_interrupted(&invalid));
    let closed = HyperDhtError::SecretStream(SecretStreamError::Io(std::io::Error::new(
        std::io::ErrorKind::ConnectionReset,
        "owned connection closed",
    )));
    assert!(builtin_setup_interrupted(&closed));
    let closed = HyperDhtError::SecretStream(SecretStreamError::Io(std::io::Error::other(
        libudx::UdxError::StreamClosed,
    )));
    assert!(builtin_setup_interrupted(&closed));
    let runtime_gone = HyperDhtError::SecretStream(SecretStreamError::Io(std::io::Error::other(
        libudx::UdxError::RuntimeGone,
    )));
    assert!(!builtin_setup_interrupted(&runtime_gone));
    let invalid = HyperDhtError::SecretStream(SecretStreamError::Io(std::io::Error::other(
        libudx::UdxError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid payload",
        )),
    )));
    assert!(!builtin_setup_interrupted(&invalid));
}
