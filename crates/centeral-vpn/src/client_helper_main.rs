//! Private client-role orchestration. The fixed helper executable invokes this only for its two
//! exact client-role argv values. All resources remain owned through normal closure or suspension.
#![forbid(unsafe_code)]

use crate::client_helper_dispatcher::{AttachmentAttempt, HelperDispatcher, VerifiedInvocation};
use crate::client_helper_protocol::{FrameReceiver, ReceivedFrame};
use crate::route_executor::allocation::{ClientReservation, ReservationJob, start_reserve};
use std::collections::BTreeSet;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, MissedTickBehavior, interval};

pub struct ClientRoleOutcome {
    pub closed_normally: bool,
    pub failures: BTreeSet<&'static str>,
    pub packet_failure: Option<String>,
}
impl ClientRoleOutcome {
    pub fn passed(&self) -> bool {
        self.closed_normally && self.failures.is_empty() && self.packet_failure.is_none()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Reserve,
    Offer,
    Coverage,
    BindStart,
    BindWait,
    AdoptCleanup,
    RouteStart,
    RouteWait,
    PacketStart,
    PacketReady,
    ActivateStart,
    ActivateDispatchWait,
    ActivateWait,
    Active,
    StopPackets,
    JoinPackets,
    SuspendStart,
    SuspendWait,
    SuspendedPublish,
    Suspended,
    CloseStart,
    CloseWait,
    NetworkClosedPublish,
    RestoreMarks,
    AwaitProviderRelease,
    ReleaseStart,
    ReleaseWait,
    ReleaseRetry,
    ReleaseNeverOffered,
    TerminalPublish,
    AwaitNormalEof,
    HeldError,
}

pub async fn run_client_role() -> io::Result<ClientRoleOutcome> {
    let invocation = VerifiedInvocation::take_inherited()?;
    let mut reader = FrameReceiver::bootstrap_only();
    let bootstrap_deadline = Instant::now() + Duration::from_secs(30);
    let mut ticker = interval(Duration::from_millis(20));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        match invocation.try_read_bootstrap(&mut reader) {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) if transient(&error) => {}
            Err(error) => return Err(error),
        }
        if Instant::now() >= bootstrap_deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        ticker.tick().await;
    }
    let ReceivedFrame::Bootstrap {
        bootstrap,
        packet_channel,
    } = reader.into_frame()?
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected one private bootstrap",
        ));
    };
    let mut attempt = AttachmentAttempt::start(invocation, bootstrap, packet_channel)?;
    let connection_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        tokio::select! {
            result = attempt.wait_connected() => { result?; break; },
            _ = ticker.tick() => {
                if Instant::now() >= connection_deadline {
                    attempt.close_and_join().await?;
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
        }
    }
    loop {
        match attempt.try_handshake() {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) if transient(&error) => {}
            Err(error) => {
                attempt.close_and_join().await?;
                return Err(error);
            }
        }
        ticker.tick().await;
    }
    let dispatcher = attempt.finish()?;
    drive(dispatcher).await
}

async fn drive(mut dispatcher: HelperDispatcher) -> io::Result<ClientRoleOutcome> {
    let mut failures = BTreeSet::new();
    let mut ticker = interval(Duration::from_millis(20));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let ticket = match dispatcher.begin_route_installation() {
        Ok(ticket) => ticket,
        Err(_) => {
            failures.insert("Original route intent could not start");
            dispatcher.close_before_reservation()?;
            return finish_empty_preparation(dispatcher, failures).await;
        }
    };
    // Store the join owner immediately; no cancellation can discard a running reservation.
    let mut reserve: Option<ReservationJob> = Some(start_reserve(
        Arc::new(dispatcher.attachment()),
        dispatcher.configuration().clone(),
    ));
    let mut reservation: Option<ClientReservation> = None;
    let mut phase = Phase::Reserve;
    let mut last_retry = Instant::now();
    macro_rules! wait_step {
        ($future:expr) => {
            tokio::select! { result = $future => Some(result), _ = ticker.tick() => None }
        };
    }
    loop {
        if dispatcher.try_progress().is_err() {
            failures.insert("Original control channel failed");
        }
        if dispatcher.is_closed_normally() && phase == Phase::AwaitNormalEof {
            return Ok(ClientRoleOutcome {
                closed_normally: true,
                failures,
                packet_failure: dispatcher.packet_failure().map(str::to_owned),
            });
        }
        // Do not abandon an in-flight operation to follow a Stop. Its original wait must join;
        // the next safe stage then switches to packet/network closure.
        if dispatcher.explicit_disable_requested()
            && matches!(
                phase,
                Phase::Active | Phase::Coverage | Phase::Suspended | Phase::HeldError
            )
        {
            phase = if reservation.is_some() {
                Phase::AdoptCleanup
            } else {
                Phase::StopPackets
            };
        } else if dispatcher.is_revoked() && phase == Phase::Active {
            phase = Phase::StopPackets;
        }
        match phase {
            Phase::Reserve => {
                if let Some(result) =
                    wait_step!(reserve.as_mut().expect("retained reservation").wait())
                {
                    reserve.take();
                    match result {
                        Ok(owner) => {
                            reservation = Some(owner);
                            phase = Phase::Offer;
                        }
                        Err(mut failure) => {
                            failures.insert("Original root reservation failed");
                            if let Some(proof) = failure.take_never_allocated() {
                                dispatcher.close_failed_reservation(&ticket, proof)?;
                                return finish_empty_preparation(dispatcher, failures).await;
                            }
                            reservation = failure.owner;
                            if reservation.is_none() {
                                // A failed worker can leave a journal even with no returned owner.
                                // Preserve that uncertainty; it is not a preparation closure receipt.
                                failures.insert(
                                    "Original reservation ownership requires reconciliation",
                                );
                                phase = Phase::HeldError;
                                continue;
                            }
                            dispatcher.cancel_unoffered_preparation()?;
                            phase = Phase::AdoptCleanup;
                        }
                    }
                }
            }
            Phase::Offer => {
                if dispatcher.explicit_disable_requested() || dispatcher.is_revoked() {
                    dispatcher.cancel_unoffered_preparation()?;
                    phase = Phase::AdoptCleanup;
                    continue;
                }
                if let Some(result) = wait_step!(
                    dispatcher
                        .offer_reserved_policy(reservation.as_mut().expect("original reservation"))
                ) {
                    match result {
                        Ok(()) => phase = Phase::Coverage,
                        Err(_) => {
                            failures.insert("Policy offer could not complete");
                            if !dispatcher.policy_was_offered() {
                                dispatcher.cancel_unoffered_preparation()?;
                                phase = Phase::AdoptCleanup;
                            } else {
                                phase = Phase::HeldError;
                            }
                        }
                    }
                }
            }
            Phase::Coverage => {
                if dispatcher.ready_evidence().is_ok() {
                    phase = Phase::BindStart;
                } else {
                    ticker.tick().await;
                }
            }
            Phase::BindStart => {
                if dispatcher.explicit_disable_requested() {
                    phase = Phase::AdoptCleanup;
                    continue;
                }
                match dispatcher.ready_evidence().and_then(|evidence| {
                    reservation
                        .as_mut()
                        .expect("original reservation")
                        .start_bind_ready(evidence, dispatcher.registration_sender())
                        .map_err(io::Error::other)
                }) {
                    Ok(()) => phase = Phase::BindWait,
                    Err(_) => {
                        failures.insert("Original ready binding failed");
                        phase = Phase::HeldError;
                    }
                }
            }
            Phase::BindWait => {
                if let Some(result) = wait_step!(
                    reservation
                        .as_mut()
                        .expect("original reservation")
                        .wait_bind()
                ) {
                    if result.is_err() {
                        failures.insert("Original TUN preparation failed");
                        phase = Phase::AdoptCleanup;
                    } else {
                        let owner = reservation
                            .as_mut()
                            .expect("original reservation")
                            .take_network_allocation()
                            .map_err(io::Error::other)?;
                        match dispatcher.bind_network_owner(&ticket, owner) {
                            Ok(()) => {
                                reservation.take();
                                phase = if dispatcher.explicit_disable_requested() {
                                    Phase::StopPackets
                                } else {
                                    Phase::RouteStart
                                };
                            }
                            Err((_error, owner)) => {
                                // A mismatched returned owner must remain live, never be discarded.
                                return retain_unexpected_owner(dispatcher, owner, failures).await;
                            }
                        }
                    }
                }
            }
            Phase::AdoptCleanup => {
                if let Some(original) = reservation.as_mut() {
                    match original.take_cleanup_owner() {
                        Ok(owner) => match dispatcher.bind_network_owner(&ticket, owner) {
                            Ok(()) => {
                                reservation.take();
                                phase = Phase::StopPackets;
                            }
                            Err((_error, owner)) => {
                                return retain_unexpected_owner(dispatcher, owner, failures).await;
                            }
                        },
                        Err(_) => {
                            failures
                                .insert("Original partial preparation owner remains unresolved");
                            phase = Phase::HeldError;
                        }
                    }
                } else {
                    phase = Phase::StopPackets;
                }
            }
            Phase::RouteStart => {
                if dispatcher.explicit_disable_requested() {
                    phase = Phase::StopPackets;
                    continue;
                }
                if let Some(result) = wait_step!(dispatcher.start_route_preparation()) {
                    phase = if result.is_ok() {
                        Phase::RouteWait
                    } else {
                        failures.insert("Route preparation did not start");
                        Phase::HeldError
                    };
                }
            }
            Phase::RouteWait => {
                if let Some(result) = wait_step!(dispatcher.wait_route_preparation()) {
                    phase = if result.is_ok() {
                        if dispatcher.explicit_disable_requested() {
                            Phase::StopPackets
                        } else {
                            Phase::PacketStart
                        }
                    } else {
                        failures.insert("Route preparation remains incomplete");
                        Phase::HeldError
                    };
                }
            }
            Phase::PacketStart => {
                if dispatcher.explicit_disable_requested() {
                    phase = Phase::StopPackets;
                    continue;
                }
                if let Some(result) = wait_step!(dispatcher.start_packet_owner()) {
                    phase = if result.is_ok() {
                        Phase::PacketReady
                    } else {
                        failures.insert("Packet owner did not start");
                        Phase::HeldError
                    };
                }
            }
            Phase::PacketReady => {
                if dispatcher.explicit_disable_requested() || dispatcher.is_revoked() {
                    phase = Phase::StopPackets;
                    continue;
                }
                if let Some(result) = wait_step!(dispatcher.wait_packet_ready()) {
                    phase = if result.is_ok() {
                        Phase::ActivateStart
                    } else {
                        failures.insert("Original packet actor did not become ready");
                        Phase::StopPackets
                    };
                }
            }
            Phase::ActivateStart => {
                if dispatcher.explicit_disable_requested() || dispatcher.is_revoked() {
                    phase = Phase::StopPackets;
                    continue;
                }
                phase = if dispatcher.start_packet_activation().is_ok() {
                    Phase::ActivateDispatchWait
                } else {
                    failures.insert("Original activation did not start");
                    Phase::StopPackets
                };
            }
            Phase::ActivateDispatchWait => {
                if let Some(result) = wait_step!(dispatcher.wait_packet_activation_start()) {
                    phase = if result.is_ok() {
                        Phase::ActivateWait
                    } else {
                        failures.insert("Original activation dispatch failed");
                        Phase::StopPackets
                    };
                }
            }
            Phase::ActivateWait => {
                if let Some(result) = wait_step!(dispatcher.wait_packet_activation()) {
                    phase = if result.is_ok() {
                        Phase::Active
                    } else {
                        failures.insert("Original forwarding activation failed");
                        Phase::StopPackets
                    };
                }
            }
            Phase::Active => {
                ticker.tick().await;
            }
            Phase::StopPackets => {
                dispatcher.stop_packet_admission();
                phase = Phase::JoinPackets;
            }
            Phase::JoinPackets => {
                if let Some(result) = wait_step!(dispatcher.wait_packet_stop()) {
                    if result.is_ok() {
                        phase = if dispatcher.explicit_disable_requested() {
                            Phase::CloseStart
                        } else {
                            Phase::SuspendStart
                        };
                    } else {
                        failures.insert("Original packet join remains unresolved");
                        phase = Phase::HeldError;
                    }
                }
            }
            Phase::SuspendStart => {
                if dispatcher.explicit_disable_requested() {
                    phase = Phase::CloseStart;
                    continue;
                }
                if let Some(result) = wait_step!(dispatcher.start_transport_suspension()) {
                    phase = if result.is_ok() {
                        Phase::SuspendWait
                    } else {
                        failures.insert("Fail-closed suspension did not start");
                        Phase::HeldError
                    };
                }
            }
            Phase::SuspendWait => {
                if let Some(result) = wait_step!(dispatcher.wait_transport_suspension()) {
                    phase = if result.is_ok() {
                        Phase::SuspendedPublish
                    } else {
                        failures.insert("Fail-closed policy is unconfirmed");
                        Phase::HeldError
                    };
                }
            }
            Phase::SuspendedPublish => {
                if dispatcher.explicit_disable_requested() {
                    phase = Phase::CloseStart;
                    continue;
                }
                if let Some(result) = wait_step!(
                    dispatcher.publish_packet_suspended(Instant::now() + Duration::from_millis(50))
                ) {
                    match result {
                        Ok(true) => phase = Phase::Suspended,
                        Ok(false) => {}
                        Err(_) => {
                            failures.insert("Suspended status delivery failed");
                            phase = Phase::Suspended;
                        }
                    }
                }
            }
            Phase::Suspended | Phase::HeldError => {
                ticker.tick().await;
            }
            Phase::CloseStart => {
                phase = if dispatcher.start_network_close().is_ok() {
                    Phase::CloseWait
                } else {
                    failures.insert("Original network closure could not start");
                    Phase::HeldError
                };
            }
            Phase::CloseWait => {
                if let Some(result) = wait_step!(dispatcher.wait_network_close()) {
                    phase = if result.is_ok() {
                        if dispatcher.policy_was_offered() {
                            Phase::NetworkClosedPublish
                        } else {
                            Phase::ReleaseNeverOffered
                        }
                    } else {
                        failures.insert("Original network cleanup remains incomplete");
                        Phase::HeldError
                    };
                }
            }
            Phase::NetworkClosedPublish => {
                if let Some(result) = wait_step!(
                    dispatcher
                        .publish_packet_network_closed(Instant::now() + Duration::from_millis(50))
                ) {
                    match result {
                        Ok(true) => phase = Phase::RestoreMarks,
                        Ok(false) => {}
                        Err(_) => {
                            failures.insert("Network-closed packet receipt was not delivered");
                            phase = Phase::RestoreMarks;
                        }
                    }
                }
            }
            Phase::RestoreMarks => {
                if dispatcher.restore_owned_transports().is_ok() {
                    phase = Phase::AwaitProviderRelease;
                } else {
                    failures.insert("Original socket mark restoration remains incomplete");
                    ticker.tick().await;
                }
                let _ = dispatcher.enqueue_cleanup_status();
            }
            Phase::AwaitProviderRelease => {
                // Resolver close-only acknowledgments are consumed by the single dispatcher reader.
                // A released socket never gets unmarked as a substitute for proper retirement.
                if dispatcher.provider_release_observed() {
                    phase = Phase::ReleaseStart;
                } else {
                    if last_retry.elapsed() >= Duration::from_secs(1) {
                        let _ = dispatcher.enqueue_cleanup_status();
                        last_retry = Instant::now();
                    }
                    ticker.tick().await;
                }
            }
            Phase::ReleaseStart => {
                phase = if dispatcher.start_allocation_release().is_ok() {
                    Phase::ReleaseWait
                } else {
                    failures.insert("Original allocation release could not start");
                    Phase::HeldError
                };
            }
            Phase::ReleaseWait => {
                if let Some(result) = wait_step!(dispatcher.wait_allocation_release()) {
                    phase = if result.is_ok() {
                        Phase::TerminalPublish
                    } else {
                        failures.insert("Original allocation release remains pending");
                        Phase::ReleaseRetry
                    };
                }
            }
            Phase::ReleaseRetry => {
                if last_retry.elapsed() >= Duration::from_secs(1) {
                    if dispatcher.start_retry_allocation_release().is_ok() {
                        phase = Phase::ReleaseWait;
                    }
                    last_retry = Instant::now();
                }
                ticker.tick().await;
            }
            Phase::ReleaseNeverOffered => {
                if let Some(result) = wait_step!(dispatcher.release_never_offered()) {
                    phase = if result.is_ok() {
                        Phase::AwaitNormalEof
                    } else {
                        failures.insert("Never-offered preparation release remains pending");
                        Phase::HeldError
                    };
                }
            }
            Phase::TerminalPublish => {
                if let Some(result) = wait_step!(
                    dispatcher.publish_packet_closed(Instant::now() + Duration::from_millis(50))
                ) {
                    match result {
                        Ok(true) => phase = Phase::AwaitNormalEof,
                        Ok(false) => {}
                        Err(_) => {
                            failures.insert("Terminal packet receipt was not delivered");
                            phase = Phase::AwaitNormalEof;
                        }
                    }
                }
            }
            Phase::AwaitNormalEof => {
                ticker.tick().await;
            }
        }
        if !failures.is_empty() {
            dispatcher.local_failure();
        }
        // Immediate error/cleanup transitions must not become a busy loop on a shared host.
        ticker.tick().await;
    }
}

async fn finish_empty_preparation(
    mut dispatcher: HelperDispatcher,
    mut failures: BTreeSet<&'static str>,
) -> io::Result<ClientRoleOutcome> {
    // No allocator/packet owner exists on this path. Keep the original partial writer and
    // channel until the Provider observes PreparationClosed and closes it normally.
    let mut ticker = interval(Duration::from_millis(20));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        if let Err(error) = dispatcher.try_progress()
            && !transient(&error)
        {
            failures.insert("No-allocation preparation closure was not acknowledged");
            return Ok(ClientRoleOutcome {
                closed_normally: false,
                failures,
                packet_failure: None,
            });
        }
        if dispatcher.is_closed_normally() {
            return Ok(ClientRoleOutcome {
                closed_normally: true,
                failures,
                packet_failure: None,
            });
        }
        ticker.tick().await;
    }
}

/// Defensive ownership branch: a genuine but mismatched allocation is never dropped merely to
/// return an error. Its owned allocation remains held if the
/// expected authenticated underlay completion cannot be bound. No other owner's state is touched.
async fn retain_unexpected_owner(
    mut dispatcher: HelperDispatcher,
    owner: crate::route_executor::allocation::ClientNetworkAllocation,
    mut failures: BTreeSet<&'static str>,
) -> io::Result<ClientRoleOutcome> {
    failures.insert("Returned allocation identity did not match its original dispatcher");
    dispatcher.local_failure();
    // This impossible-binding branch has no legitimate proof permitting allocator release. Keep
    // the exact owner; do not manufacture a successful receipt or recycle its numeric policy.
    loop {
        let _ = dispatcher.try_progress();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = (&owner, &failures);
    }
}
fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}
