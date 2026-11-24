use super::*;
use crate::control_reply::encode_reply;
use crate::input::{KeyState, decode_packet};
use crate::types::ProviderContext;

#[cfg(feature = "provider-route")]
#[path = "viewer_provider_tests.rs"]
mod provider_tests;

#[path = "viewer_host_stop_tests.rs"]
mod host_stop_tests;

struct OwnedPair {
    host: TransportSession,
    host_binding: StreamBinding,
    viewer: Box<dyn LiveMedia>,
    _stop: watch::Sender<bool>,
}

async fn owned_pair(name: &str) -> Result<OwnedPair, String> {
    let host_binding = StreamBinding {
        local_account: "loopback-host".into(),
        remote_account: "loopback-viewer".into(),
        session_id: name.into(),
        generation: 1,
    };
    let viewer_binding = StreamBinding {
        local_account: host_binding.remote_account.clone(),
        remote_account: host_binding.local_account.clone(),
        ..host_binding.clone()
    };
    let (mut host, offer) = transport::start_host(
        host_binding.clone(),
        TransportConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            peer_routes: Vec::new(),
            h264_profile_level_id: 0x42e01f,
            initial_bitrate_bps: 2_000_000,
        },
    )
    .await?;
    let (stop, stop_rx) = watch::channel(false);
    // This regression does not connect to a Provider or capture a display. It
    // exercises real owned loopback WebRTC control and the viewer lifecycle.
    let start = ViewerBackend::new()
        .start_viewer(
            StartContext {
                provider: ProviderContext {
                    account_id: viewer_binding.local_account.clone(),
                    generation: 1,
                    endpoint: centeral_sdk::Endpoint {
                        port: 1,
                        token: "unused-test-endpoint".into(),
                    },
                },
                binding: viewer_binding,
                want_control: true,
                source_id: None,
                provider_route: None,
                stop: stop_rx,
            },
            Description {
                sdp: offer.sdp,
                candidates: vec![offer.local_candidate],
            },
            VideoFormat {
                width: 640,
                height: 480,
                fps: 30,
                sps_annex_b: vec![0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f],
                pps_annex_b: vec![0, 0, 0, 1, 0x68, 0xce, 6, 0xe2],
            },
            true,
        )
        .await;
    let StartedViewer { mut media, answer } = match start {
        Ok(viewer) => viewer,
        Err(mut failure) => {
            let cleanup_joined = if let Some(cleanup) = failure.cleanup.as_mut() {
                cleanup.stop().await.joined
            } else {
                true
            };
            let host_result = host.stop().await;
            return Err(format!(
                "Viewer setup failed: {}; cleanup joined: {cleanup_joined}; host stop: {host_result:?}",
                failure.message,
            ));
        }
    };
    if let Err(error) = host
        .apply_answer(&host_binding, &answer.sdp, answer.candidates)
        .await
    {
        let viewer_result = media.stop().await;
        let host_result = host.stop().await;
        return Err(format!(
            "Answer setup failed: {error}; viewer joined: {}; host stop: {host_result:?}",
            viewer_result.joined,
        ));
    }
    Ok(OwnedPair {
        host,
        host_binding,
        viewer: media,
        _stop: stop,
    })
}

async fn wait_ready(pair: &mut OwnedPair) -> Result<(), String> {
    let mut host_feedback = pair.host.encoder_feedback();
    while !host_feedback.borrow().control_ready {
        host_feedback
            .changed()
            .await
            .map_err(|_| "Host feedback closed before ready")?;
    }
    loop {
        match pair.viewer.next_event().await? {
            MediaEvent::ControlReady(true) => return Ok(()),
            MediaEvent::Failed(error) => return Err(error),
            MediaEvent::Ended => return Err("Viewer ended before control became ready".into()),
            _ => {}
        }
    }
}

async fn receive_input(pair: &mut OwnedPair) -> Result<InputPacket, String> {
    loop {
        tokio::select! {
            bytes = pair.host.next_control() => {
                return decode_packet(&bytes.ok_or("Host control closed before input")?)
                    .map_err(|error| error.to_string());
            }
            event = pair.viewer.next_event() => {
                match event? {
                    MediaEvent::Failed(error) => return Err(error),
                    MediaEvent::Ended => return Err("Viewer ended before queued input arrived".into()),
                    _ => {}
                }
            }
        }
    }
}

fn queue_input(pair: &mut OwnedPair, event: InputEvent) -> Result<(), String> {
    let bytes = serde_json::to_vec(&event).map_err(|_| "Could not encode test input")?;
    match pair.viewer.try_input(bytes) {
        InputAdmission::Accepted => Ok(()),
        InputAdmission::NotReady => Err("Viewer rejected input while expected ready".into()),
        InputAdmission::Closed(error) => Err(error),
    }
}

async fn wait_release_report(pair: &mut OwnedPair) -> Result<InputReleaseReport, String> {
    loop {
        match pair.viewer.next_event().await? {
            MediaEvent::InputReleased(report) => return Ok(report),
            MediaEvent::Failed(error) => return Err(error),
            MediaEvent::Ended => return Err("Viewer ended before release acknowledgement".into()),
            _ => {}
        }
    }
}

fn host_stop_is_orderly(result: &Result<(), String>) -> bool {
    result.is_ok() || matches!(result, Err(error) if error == "desktop media connection closed")
}

#[tokio::test]
async fn failed_release_ack_is_retained_and_blocks_resume_before_any_keypress() {
    let mut pair = owned_pair("viewer-failed-release-ack")
        .await
        .expect("setup cleans any owners before returning an error");
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        wait_ready(&mut pair).await?;
        // Release before Resume covers the no-input fast path that previously
        // replaced an incomplete host report with a default success report.
        queue_input(&mut pair, InputEvent::ReleaseAll)?;
        let release = receive_input(&mut pair).await?;
        if release.input != InputEvent::ReleaseAll {
            return Err("Expected the ordered release request".to_owned());
        }
        let failure = InputReleaseReport {
            released_keys: 2,
            released_buttons: 1,
            unreleased_keys: 1,
            unreleased_buttons: 0,
            unreleased_transient: 1,
            errors: vec!["Owned test host reported incomplete release".into()],
        };
        let bytes = encode_reply(&ControlReply::InputReleased {
            sequence: release.sequence,
            report: failure.clone(),
        })?;
        pair.host.send_control(&pair.host_binding, bytes)?;
        let observed = wait_release_report(&mut pair).await?;
        if observed.unreleased_keys != 1
            || observed.unreleased_transient != 1
            || observed.errors != failure.errors
        {
            return Err("Incomplete host release report changed".to_owned());
        }
        if pair.viewer.resume_control().is_ok() {
            return Err("Viewer resumed after a failed release acknowledgement".to_owned());
        }
        let repeated = pair.viewer.pause_control().await?;
        if repeated.unreleased_keys != 1
            || repeated.unreleased_transient != 1
            || repeated.errors != failure.errors
        {
            return Err("A repeated pause replaced the incomplete release report".to_owned());
        }
        if !matches!(
            pair.viewer.try_input(
                serde_json::to_vec(&InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                })
                .map_err(|_| "Could not encode test key")?
            ),
            InputAdmission::Closed(_)
        ) {
            return Err("Viewer admitted input after incomplete release".to_owned());
        }
        Ok::<(), String>(())
    })
    .await;
    // No assertion or early return is allowed while either transport is owned.
    let viewer_stop = pair.viewer.stop().await;
    let host_stop = pair.host.stop().await;
    assert!(viewer_stop.joined, "Viewer transport was not joined");
    assert!(
        host_stop_is_orderly(&host_stop),
        "Host stop result: {host_stop:?}"
    );
    assert!(outcome.is_ok(), "Owned release-ack regression timed out");
    let outcome = outcome.unwrap();
    assert!(
        outcome.is_ok(),
        "Owned release-ack regression failed: {outcome:?}"
    );
    let report = viewer_stop
        .input_release
        .expect("Incomplete release must remain in shutdown");
    assert_eq!(report.unreleased_keys, 1);
    assert_eq!(report.unreleased_transient, 1);
    assert!(!report.errors.is_empty());
}

#[tokio::test]
async fn direct_release_without_ack_times_out_and_joins_the_viewer_transport() {
    let mut pair = owned_pair("viewer-missing-release-ack")
        .await
        .expect("setup cleans any owners before returning an error");
    let outcome = tokio::time::timeout(Duration::from_secs(12), async {
        wait_ready(&mut pair).await?;
        pair.viewer.resume_control()?;
        queue_input(
            &mut pair,
            InputEvent::Key {
                code: 30,
                state: KeyState::Pressed,
            },
        )?;
        let resume = receive_input(&mut pair).await?;
        let key = receive_input(&mut pair).await?;
        if resume.input != InputEvent::Resume
            || key.input
                != (InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                })
            || key.sequence != resume.sequence + 1
        {
            return Err("Viewer changed initial control ordering".to_owned());
        }
        queue_input(&mut pair, InputEvent::ReleaseAll)?;
        let release = receive_input(&mut pair).await?;
        if release.input != InputEvent::ReleaseAll || release.sequence != key.sequence + 1 {
            return Err("Viewer changed the release sequence".to_owned());
        }
        // Keep the host transport alive while withholding only the ACK. The
        // viewer's normal event path must enforce its own release deadline.
        loop {
            match pair.viewer.next_event().await? {
                MediaEvent::Failed(error)
                    if error == "Remote input release acknowledgement timed out" =>
                {
                    break;
                }
                MediaEvent::Failed(error) => return Err(error),
                MediaEvent::Ended => {
                    return Err("Viewer ended without the missing-ACK diagnosis".into());
                }
                _ => {}
            }
        }
        if pair.viewer.resume_control().is_ok() {
            return Err("Viewer resumed after missing release acknowledgement".to_owned());
        }
        Ok::<(), String>(())
    })
    .await;
    let viewer_stop = pair.viewer.stop().await;
    let host_stop = pair.host.stop().await;
    assert!(
        viewer_stop.joined,
        "Viewer transport was not joined after its release deadline"
    );
    assert!(
        host_stop_is_orderly(&host_stop),
        "Host stop result: {host_stop:?}"
    );
    assert!(outcome.is_ok(), "Owned missing-ack regression timed out");
    let outcome = outcome.unwrap();
    assert!(
        outcome.is_ok(),
        "Owned missing-ack regression failed: {outcome:?}"
    );
    let report = viewer_stop
        .input_release
        .expect("Unconfirmed release must remain in shutdown");
    assert!(
        report
            .errors
            .iter()
            .any(|error| error.contains("acknowledgement timed out"))
    );
}

fn send_reply(pair: &OwnedPair, reply: ControlReply) -> Result<(), String> {
    pair.host
        .send_control(&pair.host_binding, encode_reply(&reply)?)
}

async fn wait_control_state(pair: &mut OwnedPair, active: bool) -> Result<(), String> {
    loop {
        match pair.viewer.next_event().await? {
            MediaEvent::ControlPermission {
                permitted: true,
                active: observed,
            } if observed == active => {
                return Ok(());
            }
            MediaEvent::ControlPermission { .. } => {
                return Err("Viewer reported an unexpected control permission state".into());
            }
            MediaEvent::Failed(error) => return Err(error),
            MediaEvent::Ended => return Err("Viewer ended before control status arrived".into()),
            _ => {}
        }
    }
}

async fn receive_input_before_control_ack(pair: &mut OwnedPair) -> Result<InputPacket, String> {
    loop {
        tokio::select! {
            bytes = pair.host.next_control() => {
                return decode_packet(&bytes.ok_or("Host closed before control request")?)
                    .map_err(|error| error.to_string());
            }
            event = pair.viewer.next_event() => {
                match event? {
                    MediaEvent::ControlPermission { active: true, .. } => {
                        return Err("Viewer claimed active control before the host acknowledged Resume".into());
                    }
                    MediaEvent::Failed(error) => return Err(error),
                    MediaEvent::Ended => return Err("Viewer ended before control acknowledgement".into()),
                    _ => {}
                }
            }
        }
    }
}

#[tokio::test]
async fn host_idle_pause_allows_explicit_resume_and_old_pause_cannot_undo_it() {
    let mut pair = owned_pair("viewer-idle-and-delayed-pause")
        .await
        .expect("setup cleans any owners before returning an error");
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        wait_ready(&mut pair).await?;
        pair.viewer.resume_control()?;
        queue_input(
            &mut pair,
            InputEvent::Key {
                code: 30,
                state: KeyState::Pressed,
            },
        )?;
        let initial_resume = receive_input_before_control_ack(&mut pair).await?;
        let initial_key = receive_input_before_control_ack(&mut pair).await?;
        if initial_resume.input != InputEvent::Resume
            || initial_key.input
                != (InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                })
            || initial_key.sequence != initial_resume.sequence + 1
        {
            return Err("Initial control ordering changed".to_owned());
        }
        send_reply(
            &pair,
            ControlReply::ControlState {
                sequence: initial_resume.sequence,
                permitted: true,
                active: true,
            },
        )?;
        wait_control_state(&mut pair, true).await?;
        send_reply(
            &pair,
            ControlReply::ControlState {
                sequence: initial_key.sequence,
                permitted: true,
                active: false,
            },
        )?;
        wait_control_state(&mut pair, false).await?;
        let key_bytes = serde_json::to_vec(&InputEvent::Key {
            code: 31,
            state: KeyState::Pressed,
        })
        .map_err(|_| "Could not encode test key")?;
        if pair.viewer.try_input(key_bytes) != InputAdmission::NotReady {
            return Err("Host idle pause did not close viewer input admission".to_owned());
        }
        let pause_release = receive_input(&mut pair).await?;
        if pause_release.input != InputEvent::ReleaseAll
            || pause_release.sequence != initial_key.sequence + 1
        {
            return Err("Host idle pause did not queue an ordered release".to_owned());
        }
        send_reply(
            &pair,
            ControlReply::InputReleased {
                sequence: pause_release.sequence,
                report: InputReleaseReport::default(),
            },
        )?;
        if !release_complete(&wait_release_report(&mut pair).await?) {
            return Err("Host idle pause did not confirm release".to_owned());
        }
        pair.viewer.resume_control()?;
        let fresh_resume = receive_input_before_control_ack(&mut pair).await?;
        if fresh_resume.input != InputEvent::Resume
            || fresh_resume.sequence != pause_release.sequence + 1
        {
            return Err("Explicit Resume did not reach the host after idle pause".to_owned());
        }
        // Only the matching host acknowledgement can publish active control.
        // The earlier pause on this ordered channel cannot undo the new Resume.
        send_reply(
            &pair,
            ControlReply::ControlState {
                sequence: initial_key.sequence,
                permitted: true,
                active: false,
            },
        )?;
        send_reply(
            &pair,
            ControlReply::ControlState {
                sequence: fresh_resume.sequence,
                permitted: true,
                active: true,
            },
        )?;
        wait_control_state(&mut pair, true).await?;
        queue_input(
            &mut pair,
            InputEvent::Key {
                code: 31,
                state: KeyState::Pressed,
            },
        )?;
        let fresh_key = receive_input(&mut pair).await?;
        if fresh_key.input
            != (InputEvent::Key {
                code: 31,
                state: KeyState::Pressed,
            })
            || fresh_key.sequence != fresh_resume.sequence + 1
        {
            return Err("An old pause interrupted the newer input sequence".to_owned());
        }
        queue_input(&mut pair, InputEvent::ReleaseAll)?;
        let final_release = receive_input(&mut pair).await?;
        if final_release.input != InputEvent::ReleaseAll
            || final_release.sequence != fresh_key.sequence + 1
        {
            return Err("Final release was not ordered after resumed input".to_owned());
        }
        send_reply(
            &pair,
            ControlReply::InputReleased {
                sequence: final_release.sequence,
                report: InputReleaseReport::default(),
            },
        )?;
        if !release_complete(&wait_release_report(&mut pair).await?) {
            return Err("Final release was not confirmed".to_owned());
        }
        Ok::<(), String>(())
    })
    .await;
    let viewer_stop = pair.viewer.stop().await;
    let host_stop = pair.host.stop().await;
    assert!(viewer_stop.joined, "Viewer transport was not joined");
    assert!(
        host_stop_is_orderly(&host_stop),
        "Host stop result: {host_stop:?}"
    );
    assert!(outcome.is_ok(), "Owned idle/resume regression timed out");
    let outcome = outcome.unwrap();
    assert!(
        outcome.is_ok(),
        "Owned idle/resume regression failed: {outcome:?}"
    );
    assert!(
        viewer_stop.errors.is_empty(),
        "Viewer stop errors: {:?}",
        viewer_stop.errors
    );
    assert!(
        viewer_stop
            .input_release
            .as_ref()
            .is_some_and(release_complete)
    );
}
