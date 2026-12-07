use super::*;
use crate::control_reply::{ControlAck, decode_ack};

// These use real owned WebRTC transports with a protocol-only host fixture.
// Native key release and the actual host Stop actor are covered separately.
fn same_report(actual: &InputReleaseReport, expected: &InputReleaseReport) -> bool {
    actual.released_keys == expected.released_keys
        && actual.released_buttons == expected.released_buttons
        && actual.unreleased_keys == expected.unreleased_keys
        && actual.unreleased_buttons == expected.unreleased_buttons
        && actual.unreleased_transient == expected.unreleased_transient
        && actual.errors == expected.errors
}

async fn terminal_report_after_disabled_input(
    viewer: &mut dyn LiveMedia,
) -> Result<InputReleaseReport, String> {
    let mut input_disabled = false;
    loop {
        match viewer.next_event().await? {
            MediaEvent::ControlPermission {
                permitted: false,
                active: false,
            } => {
                input_disabled = true;
            }
            MediaEvent::ControlPermission { .. } => {
                return Err("Terminal receipt did not disable remote control".into());
            }
            MediaEvent::InputReleased(report) if input_disabled => return Ok(report),
            MediaEvent::InputReleased(_) => {
                return Err("Terminal report arrived before input admission closed".into());
            }
            MediaEvent::Failed(error) => return Err(error),
            MediaEvent::Ended => {
                return Err("Viewer ended before its terminal release report".into());
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn pre_resume_host_stop_zero_sequence_is_acknowledged_during_pause() {
    let mut pair = owned_pair("viewer-host-stop-before-resume")
        .await
        .expect("setup closes owned transports before returning an error");
    let outcome = tokio::time::timeout(Duration::from_secs(12), async {
        wait_ready(&mut pair).await?;
        send_reply(
            &pair,
            ControlReply::HostStopping {
                stop_id: 1,
                sequence: 0,
                report: InputReleaseReport::default(),
            },
        )?;
        let observed = terminal_report_after_disabled_input(pair.viewer.as_mut()).await?;
        if !same_report(&observed, &InputReleaseReport::default()) {
            return Err("Stopping before Resume fabricated remote input debt".to_owned());
        }
        if pair.viewer.resume_control().is_ok() {
            return Err("Viewer resumed after the host's terminal receipt".to_owned());
        }
        let host = &mut pair.host;
        let binding = &pair.host_binding;
        // The host waits for a consumed ACK, not merely send_control acceptance.
        // Pause must drive the retained terminal handshake without allocating an
        // InputPacket sequence or closing the RTC worker before confirmation.
        let (paused, host_observed) = tokio::join!(pair.viewer.pause_control(), async {
            let bytes = host
                .next_control()
                .await
                .ok_or("Host closed before terminal ACK")?;
            let ack = decode_ack(&bytes)?;
            if ack
                != (ControlAck::HostStopped {
                    stop_id: 1,
                    sequence: 0,
                })
            {
                return Err("Pre-Resume terminal ACK changed its identity or sequence".to_owned());
            }
            host.send_control(
                binding,
                encode_reply(&ControlReply::HostStopConfirmed {
                    stop_id: 1,
                    sequence: 0,
                })?,
            )?;
            host.flush_control(binding, Duration::from_secs(2)).await?;
            host.stop().await?;
            Ok::<(), String>(())
        },);
        host_observed?;
        if !same_report(&paused?, &InputReleaseReport::default()) {
            return Err("Pause replaced the terminal zero-input report".to_owned());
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
    assert!(
        outcome.is_ok(),
        "Pre-Resume terminal receipt regression timed out"
    );
    let outcome = outcome.unwrap();
    assert!(
        outcome.is_ok(),
        "Pre-Resume terminal receipt failed: {outcome:?}"
    );
    assert!(
        viewer_stop.errors.is_empty(),
        "Viewer stop warnings: {:?}",
        viewer_stop.errors
    );
    let report = viewer_stop
        .input_release
        .expect("Retain the actual terminal report");
    assert!(same_report(&report, &InputReleaseReport::default()));
}

#[tokio::test]
async fn simultaneous_pause_retains_negative_terminal_report_without_confirmation() {
    let mut pair = owned_pair("viewer-host-stop-during-pause")
        .await
        .expect("setup closes owned transports before returning an error");
    let expected = InputReleaseReport {
        released_keys: 2,
        released_buttons: 1,
        unreleased_keys: 1,
        unreleased_buttons: 2,
        unreleased_transient: 1,
        errors: vec!["Owned protocol fixture could not release all input".into()],
    };
    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        wait_ready(&mut pair).await?;
        pair.viewer.resume_control()?;
        let resume = receive_input_before_control_ack(&mut pair).await?;
        if resume.input != InputEvent::Resume {
            return Err("Expected an ordered Resume before the test key".to_owned());
        }
        send_reply(
            &pair,
            ControlReply::ControlState {
                sequence: resume.sequence,
                permitted: true,
                active: true,
            },
        )?;
        wait_control_state(&mut pair, true).await?;
        queue_input(
            &mut pair,
            InputEvent::Key {
                code: 30,
                state: KeyState::Pressed,
            },
        )?;
        let key = receive_input(&mut pair).await?;
        if key.sequence != resume.sequence + 1
            || key.input
                != (InputEvent::Key {
                    code: 30,
                    state: KeyState::Pressed,
                })
        {
            return Err("Initial remote input ordering changed".to_owned());
        }
        let host = &pair.host;
        let binding = &pair.host_binding;
        let terminal = expected.clone();
        let (paused, host_observed) = tokio::join!(pair.viewer.pause_control(), async {
            let bytes = host
                .next_control()
                .await
                .ok_or("Host closed before simultaneous release")?;
            let release = decode_packet(&bytes).map_err(|error| error.to_string())?;
            if release.input != InputEvent::ReleaseAll || release.sequence != key.sequence + 1 {
                return Err("Pause did not send the ordered release request".to_owned());
            }
            // The host's Stop boundary precedes this late ReleaseAll. Its
            // terminal report supersedes the viewer's in-progress request.
            host.send_control(
                binding,
                encode_reply(&ControlReply::HostStopping {
                    stop_id: 2,
                    sequence: key.sequence,
                    report: terminal,
                })?,
            )?;
            let bytes = host
                .next_control()
                .await
                .ok_or("Host closed before terminal ACK")?;
            let ack = decode_ack(&bytes)?;
            if ack
                != (ControlAck::HostStopped {
                    stop_id: 2,
                    sequence: key.sequence,
                })
            {
                return Err("Terminal ACK did not echo the frozen host boundary".to_owned());
            }
            // Keep both RTC workers alive but withhold only confirmation.
            // The viewer must enforce its own bounded confirmation deadline.
            Ok::<(), String>(())
        },);
        host_observed?;
        if !same_report(&paused?, &expected) {
            return Err(
                "Delivery timeout replaced the actual incomplete release report".to_owned(),
            );
        }
        if pair.viewer.resume_control().is_ok() {
            return Err("Viewer resumed after a terminal input release failure".to_owned());
        }
        let repeated = pair.viewer.pause_control().await?;
        if !same_report(&repeated, &expected) {
            return Err("Repeated pause changed the retained terminal release report".to_owned());
        }
        Ok::<(), String>(())
    })
    .await;
    let viewer_stop = pair.viewer.stop().await;
    let host_stop = pair.host.stop().await;
    assert!(
        viewer_stop.joined,
        "Viewer transport was not joined after confirmation timeout"
    );
    assert!(
        host_stop_is_orderly(&host_stop),
        "Host stop result: {host_stop:?}"
    );
    assert!(
        outcome.is_ok(),
        "Simultaneous terminal receipt regression timed out"
    );
    let outcome = outcome.unwrap();
    assert!(
        outcome.is_ok(),
        "Simultaneous terminal receipt failed: {outcome:?}"
    );
    let actual = viewer_stop
        .input_release
        .expect("Actual terminal report must survive shutdown");
    assert!(
        same_report(&actual, &expected),
        "Terminal report changed: {actual:?}"
    );
    assert!(
        viewer_stop
            .errors
            .iter()
            .any(|error| error == "The host reported incomplete remote input release"),
        "Incomplete release warning missing: {:?}",
        viewer_stop.errors
    );
    assert!(
        viewer_stop
            .errors
            .iter()
            .any(|error| error.contains("receipt delivery")),
        "Delivery uncertainty was not reported separately: {:?}",
        viewer_stop.errors
    );
    assert!(
        !actual
            .errors
            .iter()
            .any(|error| error.contains("receipt delivery")),
        "Delivery warning must not replace or contaminate the host's actual release report"
    );
}

#[tokio::test]
async fn cancelled_wait_consumes_buffered_confirmation_after_its_deadline() {
    let mut pair = owned_pair("viewer-buffered-host-stop-confirmation")
        .await
        .expect("setup closes owned transports before returning an error");
    let outcome = tokio::time::timeout(Duration::from_secs(15), async {
        wait_ready(&mut pair).await?;
        send_reply(
            &pair,
            ControlReply::HostStopping {
                stop_id: 3,
                sequence: 0,
                report: InputReleaseReport::default(),
            },
        )?;
        let observed = terminal_report_after_disabled_input(pair.viewer.as_mut()).await?;
        if !same_report(&observed, &InputReleaseReport::default()) {
            return Err("Initial terminal release report changed".to_owned());
        }
        // Poll the real pause future until the peer consumes its ACK. Selecting
        // the host branch then cancels that future while its receipt stays owned.
        let ack = tokio::select! {
            bytes = pair.host.next_control() => {
                decode_ack(&bytes.ok_or("Host closed before the retained terminal ACK")?)?
            }
            result = pair.viewer.pause_control() => {
                return Err(format!("Pause completed before host confirmation: {result:?}"));
            }
        };
        if ack
            != (ControlAck::HostStopped {
                stop_id: 3,
                sequence: 0,
            })
        {
            return Err("Cancelled wait sent a different terminal receipt".to_owned());
        }
        send_reply(
            &pair,
            ControlReply::HostStopConfirmed {
                stop_id: 3,
                sequence: 0,
            },
        )?;
        // The viewer application future stays inactive while its transport
        // consumes the confirmation and graceful peer closure.
        pair.host
            .flush_control(&pair.host_binding, Duration::from_secs(2))
            .await?;
        pair.host.stop().await?;
        tokio::time::sleep(HOST_STOP_CONFIRM_WAIT + Duration::from_millis(50)).await;
        let resumed = pair.viewer.pause_control().await?;
        if !same_report(&resumed, &InputReleaseReport::default()) {
            return Err("Resumed wait replaced the retained terminal report".to_owned());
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
    assert!(
        outcome.is_ok(),
        "Buffered confirmation regression timed out"
    );
    let outcome = outcome.unwrap();
    assert!(
        outcome.is_ok(),
        "Buffered confirmation regression failed: {outcome:?}"
    );
    assert!(
        viewer_stop.errors.is_empty(),
        "An already delivered confirmation became a timeout warning: {:?}",
        viewer_stop.errors
    );
    let report = viewer_stop
        .input_release
        .expect("Keep the terminal release report");
    assert!(same_report(&report, &InputReleaseReport::default()));
}

#[tokio::test]
async fn generic_peer_close_before_confirmation_remains_a_transport_error() {
    let mut pair = owned_pair("viewer-unconfirmed-host-close")
        .await
        .expect("setup closes owned transports before returning an error");
    let outcome = tokio::time::timeout(Duration::from_secs(12), async {
        wait_ready(&mut pair).await?;
        send_reply(
            &pair,
            ControlReply::HostStopping {
                stop_id: 4,
                sequence: 0,
                report: InputReleaseReport::default(),
            },
        )?;
        let observed = terminal_report_after_disabled_input(pair.viewer.as_mut()).await?;
        if !same_report(&observed, &InputReleaseReport::default()) {
            return Err("Initial terminal release report changed".to_owned());
        }
        let host = &mut pair.host;
        let (paused, host_observed) = tokio::join!(pair.viewer.pause_control(), async {
            let bytes = host
                .next_control()
                .await
                .ok_or("Host closed before the terminal ACK")?;
            let ack = decode_ack(&bytes)?;
            if ack
                != (ControlAck::HostStopped {
                    stop_id: 4,
                    sequence: 0,
                })
            {
                return Err("Terminal ACK changed before the unconfirmed close".to_owned());
            }
            // Deliberately omit HostStopConfirmed. A normal RTC close alone is
            // insufficient to establish the terminal handshake's completion.
            host.stop().await?;
            Ok::<(), String>(())
        });
        host_observed?;
        if !same_report(&paused?, &InputReleaseReport::default()) {
            return Err("Unconfirmed close replaced the actual terminal release report".to_owned());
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
    assert!(
        outcome.is_ok(),
        "Unconfirmed peer-close regression timed out"
    );
    let outcome = outcome.unwrap();
    assert!(
        outcome.is_ok(),
        "Unconfirmed peer-close regression failed: {outcome:?}"
    );
    let report = viewer_stop
        .input_release
        .expect("Keep the terminal release report");
    assert!(same_report(&report, &InputReleaseReport::default()));
    assert!(
        viewer_stop
            .errors
            .iter()
            .any(|error| error == "desktop media connection closed"),
        "Generic close was incorrectly normalized before confirmation: {:?}",
        viewer_stop.errors
    );
    assert!(
        viewer_stop
            .errors
            .iter()
            .any(|error| error.contains("receipt delivery")),
        "Missing confirmation lost its separate delivery warning: {:?}",
        viewer_stop.errors
    );
}
