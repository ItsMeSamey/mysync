use super::*;
use crate::transport::{ProviderDatagramIo, TransportRouteMode};
use tokio::sync::mpsc;

struct ProviderPair {
    inner: OwnedPair,
    _host_failure: watch::Sender<Option<String>>,
    viewer_failure: watch::Sender<Option<String>>,
}

fn channel_pair() -> (
    ProviderDatagramIo,
    ProviderDatagramIo,
    watch::Sender<Option<String>>,
    watch::Sender<Option<String>>,
) {
    let (host_outbound, viewer_inbound) = mpsc::channel(64);
    let (viewer_outbound, host_inbound) = mpsc::channel(64);
    let (host_failure, host_failure_rx) = watch::channel(None);
    let (viewer_failure, viewer_failure_rx) = watch::channel(None);
    (
        ProviderDatagramIo {
            outbound: host_outbound,
            inbound: host_inbound,
            failure: host_failure_rx,
            peer_stop_intent: Default::default(),
        },
        ProviderDatagramIo {
            outbound: viewer_outbound,
            inbound: viewer_inbound,
            failure: viewer_failure_rx,
            peer_stop_intent: Default::default(),
        },
        host_failure,
        viewer_failure,
    )
}

fn format() -> VideoFormat {
    VideoFormat {
        width: 640,
        height: 480,
        fps: 30,
        sps_annex_b: vec![0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f],
        pps_annex_b: vec![0, 0, 0, 1, 0x68, 0xce, 6, 0xe2],
    }
}

fn viewer_context(
    binding: StreamBinding,
    stop: watch::Receiver<bool>,
    provider_route: ProviderDatagramIo,
) -> StartContext {
    StartContext {
        provider: ProviderContext {
            account_id: binding.local_account.clone(),
            generation: 1,
            endpoint: centeral_sdk::Endpoint {
                port: 1,
                token: "unused-test-endpoint".into(),
            },
        },
        binding,
        want_control: true,
        source_id: None,
        stop,
        provider_route: Some(provider_route),
    }
}

async fn provider_pair(name: &str) -> Result<ProviderPair, String> {
    let host_binding = StreamBinding {
        local_account: "channel-host".into(),
        remote_account: "channel-viewer".into(),
        session_id: name.into(),
        generation: 1,
    };
    let viewer_binding = StreamBinding {
        local_account: host_binding.remote_account.clone(),
        remote_account: host_binding.local_account.clone(),
        ..host_binding.clone()
    };
    let (host_io, viewer_io, host_failure, viewer_failure) = channel_pair();
    // The channels stand in for one already-owned Provider route. Real str0m
    // runs at both ends; this is not a Provider IPC, authentication or WAN test.
    let (mut host, offer) = transport::start_host_with_provider(
        host_binding.clone(),
        TransportConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            peer_routes: Vec::new(),
            h264_profile_level_id: 0x42e01f,
            initial_bitrate_bps: 2_000_000,
        },
        host_io,
    )
    .await?;
    let (stop, stop_rx) = watch::channel(false);
    let started = ViewerBackend::new()
        .start_viewer(
            viewer_context(viewer_binding, stop_rx, viewer_io),
            Description {
                sdp: offer.sdp,
                candidates: vec![offer.local_candidate],
            },
            format(),
            true,
        )
        .await;
    let StartedViewer { mut media, answer } = match started {
        Ok(viewer) => viewer,
        Err(mut failure) => {
            let viewer_joined = if let Some(cleanup) = failure.cleanup.as_mut() {
                cleanup.stop().await.joined
            } else {
                true
            };
            let host_stop = host.stop().await;
            return Err(format!(
                "Provider viewer setup failed: {}; viewer joined: {viewer_joined}; host stop: {host_stop:?}",
                failure.message,
            ));
        }
    };
    if let Err(error) = host
        .apply_answer(&host_binding, &answer.sdp, answer.candidates)
        .await
    {
        let viewer_stop = media.stop().await;
        let host_stop = host.stop().await;
        return Err(format!(
            "Provider answer failed: {error}; viewer joined: {}; host stop: {host_stop:?}",
            viewer_stop.joined,
        ));
    }
    Ok(ProviderPair {
        inner: OwnedPair {
            host,
            host_binding,
            viewer: media,
            _stop: stop,
        },
        _host_failure: host_failure,
        viewer_failure,
    })
}

fn provider_peer_stopped(result: &Result<(), String>) -> bool {
    match result {
        Ok(()) => true,
        Err(error) => matches!(
            error.as_str(),
            "provider datagram route closed"
                | "provider datagram sender closed"
                | "provider datagram receiver closed"
                | "desktop media connection closed"
        ),
    }
}

async fn receive_before_active_claim(pair: &mut OwnedPair) -> Result<InputPacket, String> {
    loop {
        tokio::select! {
            bytes = pair.host.next_control() => {
                return decode_packet(&bytes.ok_or("Host control ended before Resume")?)
                    .map_err(|error| error.to_string());
            }
            event = pair.viewer.next_event() => {
                match event? {
                    MediaEvent::ControlPermission { active: true, .. } => {
                        return Err("Viewer claimed active control before the host acknowledgement".into());
                    }
                    MediaEvent::Failed(error) => return Err(error),
                    MediaEvent::Ended => return Err("Viewer ended before Resume reached the host".into()),
                    _ => {}
                }
            }
        }
    }
}

#[tokio::test]
async fn provider_channels_start_viewer_and_publish_control_only_after_host_ack() {
    let mut fixture = provider_pair("viewer-provider-route-control")
        .await
        .expect("setup closes owned transports before returning an error");
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        let pair = &mut fixture.inner;
        wait_ready(pair).await?;
        if pair.host.encoder_feedback().borrow().route_mode
            != TransportRouteMode::ProviderOrderedDatagram
        {
            return Err("Host did not use the Provider datagram route".to_owned());
        }
        pair.viewer.resume_control()?;
        let resume = receive_before_active_claim(pair).await?;
        if resume.input != InputEvent::Resume {
            return Err("Provider route changed the Resume payload".to_owned());
        }
        send_reply(
            pair,
            ControlReply::ControlState {
                sequence: resume.sequence,
                permitted: true,
                active: true,
            },
        )?;
        wait_control_state(pair, true).await?;
        queue_input(
            pair,
            InputEvent::Key {
                code: 30,
                state: KeyState::Pressed,
            },
        )?;
        let key = receive_input(pair).await?;
        if key.input
            != (InputEvent::Key {
                code: 30,
                state: KeyState::Pressed,
            })
            || key.sequence != resume.sequence + 1
        {
            return Err("Provider route changed control payload or ordering".to_owned());
        }
        queue_input(pair, InputEvent::ReleaseAll)?;
        let release = receive_input(pair).await?;
        if release.input != InputEvent::ReleaseAll || release.sequence != key.sequence + 1 {
            return Err("Provider route changed release ordering".to_owned());
        }
        send_reply(
            pair,
            ControlReply::InputReleased {
                sequence: release.sequence,
                report: InputReleaseReport::default(),
            },
        )?;
        if !release_complete(&wait_release_report(pair).await?) {
            return Err("Provider route did not deliver the release acknowledgement".to_owned());
        }
        Ok::<(), String>(())
    })
    .await;
    let viewer_stop = fixture.inner.viewer.stop().await;
    let host_stop = fixture.inner.host.stop().await;
    assert!(
        viewer_stop.joined,
        "Provider viewer transport was not joined"
    );
    assert!(
        provider_peer_stopped(&host_stop),
        "Host stop result: {host_stop:?}"
    );
    assert!(
        outcome.is_ok(),
        "Provider-channel viewer regression timed out"
    );
    let outcome = outcome.unwrap();
    assert!(
        outcome.is_ok(),
        "Provider-channel viewer regression failed: {outcome:?}"
    );
    assert!(
        viewer_stop.errors.is_empty(),
        "Viewer stop errors: {:?}",
        viewer_stop.errors
    );
}

#[tokio::test]
async fn provider_route_failure_is_retained_when_viewer_joins() {
    let mut fixture = provider_pair("viewer-provider-route-failure")
        .await
        .expect("setup closes owned transports before returning an error");
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        wait_ready(&mut fixture.inner).await?;
        fixture
            .viewer_failure
            .send_replace(Some("Owned test route ended".into()));
        loop {
            match fixture.inner.viewer.next_event().await? {
                MediaEvent::Failed(_) | MediaEvent::Ended => break,
                _ => {}
            }
        }
        if fixture.inner.viewer.resume_control().is_ok() {
            return Err("Viewer admitted Resume after its Provider route failed".to_owned());
        }
        Ok::<(), String>(())
    })
    .await;
    let viewer_stop = fixture.inner.viewer.stop().await;
    let host_stop = fixture.inner.host.stop().await;
    assert!(
        viewer_stop.joined,
        "Failed Provider viewer transport was not joined"
    );
    assert!(
        provider_peer_stopped(&host_stop),
        "Host stop result: {host_stop:?}"
    );
    assert!(
        outcome.is_ok(),
        "Provider route-failure regression timed out"
    );
    let outcome = outcome.unwrap();
    assert!(
        outcome.is_ok(),
        "Provider route-failure regression failed: {outcome:?}"
    );
    assert!(
        viewer_stop
            .errors
            .iter()
            .any(|error| error == "provider datagram route failed: Owned test route ended"),
        "Original route failure was not retained: {:?}",
        viewer_stop.errors
    );
}

#[tokio::test]
async fn cancelled_provider_viewer_start_returns_without_owning_transport_cleanup() {
    let (host_io, viewer_io, _host_failure, _viewer_failure) = channel_pair();
    let (_stop, stop_rx) = watch::channel(true);
    let result = ViewerBackend::new()
        .start_viewer(
            viewer_context(
                StreamBinding {
                    local_account: "cancelled-viewer".into(),
                    remote_account: "unused-host".into(),
                    session_id: "cancelled-provider-viewer".into(),
                    generation: 1,
                },
                stop_rx,
                viewer_io,
            ),
            Description {
                sdp: String::new(),
                candidates: vec![SocketAddr::from(([127, 0, 0, 1], 1))],
            },
            format(),
            true,
        )
        .await;
    // Even an unexpected successful start must be stopped before an assertion.
    let (cancelled, cleanup_joined, had_cleanup) = match result {
        Ok(mut started) => (false, started.media.stop().await.joined, true),
        Err(mut failure) => {
            let had_cleanup = failure.cleanup.is_some();
            let cleanup_joined = if let Some(cleanup) = failure.cleanup.as_mut() {
                cleanup.stop().await.joined
            } else {
                true
            };
            (
                failure.message == "Desktop viewing was cancelled",
                cleanup_joined,
                had_cleanup,
            )
        }
    };
    assert!(
        cancelled,
        "Cancelled startup did not retain its cancellation result"
    );
    assert!(cleanup_joined, "Unexpected startup cleanup was not joined");
    assert!(
        !had_cleanup,
        "Already-cancelled startup created a live transport owner"
    );
    assert!(
        host_io.outbound.is_closed() && host_io.inbound.is_closed(),
        "Cancelled startup retained its Provider channel endpoints"
    );
}

#[tokio::test]
async fn confirmed_host_stop_does_not_normalize_a_specific_provider_failure() {
    use crate::control_reply::{ControlAck, decode_ack};

    let mut fixture = provider_pair("viewer-specific-failure-after-confirmation")
        .await
        .expect("setup closes owned transports before returning an error");
    let failure = fixture.viewer_failure.clone();
    let outcome = tokio::time::timeout(Duration::from_secs(12), async {
        let pair = &mut fixture.inner;
        wait_ready(pair).await?;
        send_reply(
            pair,
            ControlReply::HostStopping {
                stop_id: 7,
                sequence: 0,
                report: InputReleaseReport::default(),
            },
        )?;
        loop {
            match pair.viewer.next_event().await? {
                MediaEvent::InputReleased(_) => break,
                MediaEvent::Failed(error) => return Err(error),
                MediaEvent::Ended => return Err("Viewer ended before the terminal receipt".into()),
                _ => {}
            }
        }
        let host = &pair.host;
        let binding = &pair.host_binding;
        let (paused, peer) = tokio::join!(pair.viewer.pause_control(), async {
            let bytes = host
                .next_control()
                .await
                .ok_or("Host ended before terminal ACK")?;
            if decode_ack(&bytes)?
                != (ControlAck::HostStopped {
                    stop_id: 7,
                    sequence: 0,
                })
            {
                return Err("The terminal ACK did not match the owned stream".to_owned());
            }
            host.send_control(
                binding,
                encode_reply(&ControlReply::HostStopConfirmed {
                    stop_id: 7,
                    sequence: 0,
                })?,
            )?;
            // Deliver the confirmation before ending this fixture's route.
            // The actual viewer must retain this specific transport error.
            host.flush_control(binding, Duration::from_secs(2)).await?;
            failure.send_replace(Some("Owned route failed after confirmation".into()));
            Ok::<(), String>(())
        });
        peer?;
        if !release_complete(&paused?) {
            return Err("A route failure replaced the host's actual clean input report".into());
        }
        Ok::<(), String>(())
    })
    .await;
    let viewer_stop = fixture.inner.viewer.stop().await;
    let host_stop = fixture.inner.host.stop().await;
    assert!(viewer_stop.joined, "Failed viewer transport was not joined");
    assert!(
        provider_peer_stopped(&host_stop),
        "Host stop result: {host_stop:?}"
    );
    assert!(
        outcome.is_ok(),
        "Specific post-confirmation failure test timed out"
    );
    let outcome = outcome.unwrap();
    assert!(
        outcome.is_ok(),
        "Specific post-confirmation failure test failed: {outcome:?}"
    );
    assert!(
        viewer_stop.errors.iter().any(|error| error
            == "provider datagram route failed: Owned route failed after confirmation"),
        "Specific failure was normalized away: {:?}",
        viewer_stop.errors
    );
    assert!(
        !viewer_stop
            .errors
            .iter()
            .any(|error| error.contains("receipt delivery")),
        "Delivered confirmation was lost: {:?}",
        viewer_stop.errors
    );
    assert!(release_complete(
        viewer_stop
            .input_release
            .as_ref()
            .expect("Retain terminal report")
    ));
}
