//! Bounded preference for authenticated, interface-matched route candidates.
//! A probe response is not encrypted-stream or physical-LAN proof. The caller
//! retains its normal encrypted establishment and observed-route commit checks.

use std::future::{Future, poll_fn};
use std::task::Poll;
use std::time::Duration;
use tokio::time::{Instant, sleep_until};

const PROBE_STAGGER: Duration = Duration::from_millis(25);

/// Try the caller's bounded, deduplicated ranked candidates while fallback progresses.
/// A completed fallback stays owned and is never polled again. No tasks are
/// spawned: cancelling this future drops its exact children and retained result.
/// The budget bounds preference delay, not the existing fallback's own timeout.
pub(crate) async fn prefer_ranked_candidates<T, E, L, I, F, P>(
    first: L,
    following: I,
    fallback: F,
    budget: Duration,
    fallback_is_preferred: P,
) -> Result<T, E>
where
    L: Future<Output = Result<T, E>>,
    I: Iterator<Item = L>,
    F: Future<Output = Result<T, E>>,
    P: Fn(&T) -> bool,
{
    let started = Instant::now();
    let expires = started + budget;
    let candidate = async move {
        let mut following = following.peekable();
        if following.peek().is_none() {
            return first.await;
        }
        // Keep earlier probes eligible while admitting later addresses gradually.
        // A dropped waiter does not cancel an RPC already queued at the DHT actor.
        let mut active = vec![Box::pin(first)];
        let mut next_slot = started + PROBE_STAGGER;
        let next = sleep_until(next_slot);
        tokio::pin!(next);
        let mut last_error = None;
        poll_fn(|cx| {
            loop {
                let mut index = 0;
                while index < active.len() {
                    match active[index].as_mut().poll(cx) {
                        Poll::Ready(Ok(route)) => return Poll::Ready(Ok(route)),
                        Poll::Ready(Err(error)) => {
                            last_error = Some(error);
                            drop(active.remove(index));
                        }
                        Poll::Pending => index += 1,
                    }
                }
                if following.peek().is_none() {
                    return if active.is_empty() {
                        Poll::Ready(Err(last_error.take().expect("all ranked probes failed")))
                    } else {
                        Poll::Pending
                    };
                }
                let now = Instant::now();
                if now >= expires
                    || (!active.is_empty()
                        && now < next_slot
                        && next.as_mut().poll(cx).is_pending())
                {
                    return Poll::Pending;
                }
                active.push(Box::pin(
                    following.next().expect("checked ranked candidate"),
                ));
                // A late wake can catch up overdue ranks without moving their slots.
                next_slot += PROBE_STAGGER;
                next.as_mut().reset(next_slot);
            }
        })
        .await
    };
    tokio::pin!(fallback);
    let mut completed_fallback = None;
    {
        tokio::pin!(candidate);
        let deadline = sleep_until(expires);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                biased;
                _ = &mut deadline => break,
                result = &mut candidate => match result {
                    Ok(route) => return Ok(route),
                    Err(_) => break,
                },
                result = &mut fallback, if completed_fallback.is_none() => {
                    if result.as_ref().is_ok_and(&fallback_is_preferred) {
                        return result;
                    }
                    completed_fallback = Some(result);
                }
            }
        }
    }
    // The candidate waiter is dropped before waiting for a slower fallback.
    // This is not a claim that the DHT actor's queued RPC has joined.
    match completed_fallback {
        Some(result) => result,
        None => fallback.await,
    }
}

#[cfg(test)]
pub(crate) async fn prefer_candidate<T, E, L, F, P>(
    candidate: L,
    fallback: F,
    budget: Duration,
    preferred: P,
) -> Result<T, E>
where
    L: Future<Output = Result<T, E>>,
    F: Future<Output = Result<T, E>>,
    P: Fn(&T) -> bool,
{
    prefer_ranked_candidates(candidate, std::iter::empty(), fallback, budget, preferred).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::time::sleep;

    const BUDGET: Duration = Duration::from_millis(250);

    struct OwnedRoute {
        local: bool,
        drops: Arc<AtomicUsize>,
    }
    impl Drop for OwnedRoute {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn route(local: bool, drops: &Arc<AtomicUsize>) -> OwnedRoute {
        OwnedRoute {
            local,
            drops: drops.clone(),
        }
    }
    fn preferred(route: &OwnedRoute) -> bool {
        route.local
    }

    struct ProbeWaiter<'a>(&'a AtomicUsize);
    impl Drop for ProbeWaiter<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn ranked_fixture(
        responsive: Option<usize>,
        poll_gap: Duration,
    ) -> (usize, Vec<(usize, Duration)>, usize, Duration) {
        let start = Instant::now();
        let started = std::sync::Mutex::new(Vec::new());
        let dropped = AtomicUsize::new(0);
        let probe = |rank| {
            let (started, dropped) = (&started, &dropped);
            async move {
                started.lock().unwrap().push((rank, Instant::now() - start));
                let _owned_waiter = ProbeWaiter(dropped);
                if Some(rank) == responsive {
                    sleep(Duration::from_millis(10)).await;
                    Ok::<_, ()>(rank)
                } else {
                    std::future::pending().await
                }
            }
        };
        // Rank 0 denotes the ordinary, immediately available nonlocal fallback.
        let selected = {
            let mut selector = std::pin::pin!(prefer_ranked_candidates(
                probe(1),
                (2..=8).map(probe),
                async { Ok(0) },
                BUDGET,
                |_| false,
            ));
            if !poll_gap.is_zero() {
                assert!(
                    poll_fn(|cx| Poll::Ready(selector.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                assert_eq!(*started.lock().unwrap(), [(1, Duration::ZERO)]);
                tokio::time::advance(poll_gap).await;
                assert_eq!(*started.lock().unwrap(), [(1, Duration::ZERO)]);
            }
            selector.await.unwrap()
        };
        (
            selected,
            started.into_inner().unwrap(),
            dropped.load(Ordering::SeqCst),
            Instant::now() - start,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn last_ranked_candidate_beats_ready_public_fallback_when_seven_endpoints_are_stale() {
        let (selected, started, dropped, elapsed) = ranked_fixture(Some(8), Duration::ZERO).await;
        assert_eq!(selected, 8);
        assert_eq!(
            started,
            (1..=8)
                .map(|rank| (rank, Duration::from_millis((rank as u64 - 1) * 25)))
                .collect::<Vec<_>>()
        );
        assert_eq!(dropped, 8);
        assert_eq!(elapsed, Duration::from_millis(185));
    }

    #[tokio::test(start_paused = true)]
    async fn late_selector_poll_does_not_shift_later_ranked_slots_past_the_deadline() {
        let (selected, started, dropped, elapsed) =
            ranked_fixture(Some(8), Duration::from_millis(100)).await;
        assert_eq!(selected, 8);
        assert_eq!(
            started,
            [0, 100, 100, 100, 100, 125, 150, 175]
                .into_iter()
                .enumerate()
                .map(|(index, millis)| (index + 1, Duration::from_millis(millis)))
                .collect::<Vec<_>>()
        );
        assert_eq!(dropped, 8);
        assert_eq!(elapsed, Duration::from_millis(185));
    }

    #[tokio::test(start_paused = true)]
    async fn prompt_first_response_suppresses_all_later_probe_dispatches() {
        let (selected, started, dropped, elapsed) = ranked_fixture(Some(1), Duration::ZERO).await;
        assert_eq!(selected, 1);
        assert_eq!(started, [(1, Duration::ZERO)]);
        assert_eq!(dropped, 1);
        assert_eq!(elapsed, Duration::from_millis(10));
    }

    #[tokio::test(start_paused = true)]
    async fn all_stale_releases_every_waiter_and_retains_fallback_at_original_deadline() {
        let (selected, started, dropped, elapsed) = ranked_fixture(None, Duration::ZERO).await;
        assert_eq!(selected, 0);
        assert_eq!(started.len(), 8);
        assert_eq!(dropped, 8);
        assert_eq!(elapsed, BUDGET);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_rank_advances_without_waiting_for_the_stagger() {
        let start = Instant::now();
        let probe = |rank| async move { if rank == 1 { Err(()) } else { Ok(rank) } };
        let selected = prefer_ranked_candidates(
            probe(1),
            std::iter::once(probe(2)),
            async { Ok(0) },
            BUDGET,
            |_| false,
        )
        .await
        .unwrap();
        assert_eq!(selected, 2);
        assert_eq!(Instant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn completed_nonlocal_fallback_waits_for_local_candidate_and_is_dropped_once() {
        let local_drops = Arc::new(AtomicUsize::new(0));
        let fallback_drops = Arc::new(AtomicUsize::new(0));
        let local = route(true, &local_drops);
        let fallback = route(false, &fallback_drops);
        let start = Instant::now();
        let selected = prefer_candidate(
            async {
                sleep(Duration::from_millis(20)).await;
                Ok::<_, ()>(local)
            },
            async { Ok(fallback) },
            BUDGET,
            preferred,
        )
        .await
        .unwrap();
        assert!(selected.local);
        assert_eq!(Instant::now() - start, Duration::from_millis(20));
        assert_eq!(fallback_drops.load(Ordering::SeqCst), 1);
        assert_eq!(local_drops.load(Ordering::SeqCst), 0);
        drop(selected);
        assert_eq!(local_drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_local_candidate_awaits_existing_fallback_without_preference_delay() {
        let drops = Arc::new(AtomicUsize::new(0));
        let fallback = route(false, &drops);
        let start = Instant::now();
        let selected = prefer_candidate(
            async { Err::<OwnedRoute, _>("local probe failed") },
            async {
                sleep(Duration::from_millis(10)).await;
                Ok(fallback)
            },
            BUDGET,
            preferred,
        )
        .await
        .unwrap();
        assert!(!selected.local);
        assert_eq!(Instant::now() - start, Duration::from_millis(10));
        drop(selected);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pending_candidate_releases_retained_fallback_at_original_deadline() {
        let local_drops = Arc::new(AtomicUsize::new(0));
        let fallback_drops = Arc::new(AtomicUsize::new(0));
        let local = route(true, &local_drops);
        let fallback = route(false, &fallback_drops);
        let start = Instant::now();
        let selected = prefer_candidate(
            async {
                sleep(Duration::from_secs(10)).await;
                Ok::<_, ()>(local)
            },
            async {
                sleep(Duration::from_millis(200)).await;
                Ok(fallback)
            },
            BUDGET,
            preferred,
        )
        .await
        .unwrap();
        assert!(!selected.local);
        assert_eq!(Instant::now() - start, BUDGET);
        assert_eq!(local_drops.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_drops.load(Ordering::SeqCst), 0);
        drop(selected);
        assert_eq!(fallback_drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_drops_candidate_before_waiting_for_slow_fallback() {
        let local_drops = Arc::new(AtomicUsize::new(0));
        let fallback_drops = Arc::new(AtomicUsize::new(0));
        let local = route(true, &local_drops);
        let fallback = route(false, &fallback_drops);
        let start = Instant::now();
        let selected = prefer_candidate(
            async {
                sleep(Duration::from_secs(10)).await;
                Ok::<_, ()>(local)
            },
            async {
                sleep(Duration::from_millis(300)).await;
                assert_eq!(local_drops.load(Ordering::SeqCst), 1);
                Ok(fallback)
            },
            BUDGET,
            preferred,
        )
        .await
        .unwrap();
        assert!(!selected.local);
        assert_eq!(Instant::now() - start, Duration::from_millis(300));
        drop(selected);
        assert_eq!(fallback_drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn already_observed_matching_local_route_does_not_wait_for_ping() {
        let probe_drops = Arc::new(AtomicUsize::new(0));
        let observed_drops = Arc::new(AtomicUsize::new(0));
        let probe = route(true, &probe_drops);
        let observed = route(true, &observed_drops);
        let start = Instant::now();
        let selected = prefer_candidate(
            async {
                sleep(Duration::from_secs(10)).await;
                Ok::<_, ()>(probe)
            },
            async { Ok(observed) },
            BUDGET,
            preferred,
        )
        .await
        .unwrap();
        assert!(selected.local);
        assert_eq!(Instant::now(), start);
        assert_eq!(probe_drops.load(Ordering::SeqCst), 1);
        drop(selected);
        assert_eq!(observed_drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn fallback_error_does_not_preempt_local_success_and_is_preserved_if_both_fail() {
        let drops = Arc::new(AtomicUsize::new(0));
        let local = route(true, &drops);
        let selected = prefer_candidate(
            async {
                sleep(Duration::from_millis(10)).await;
                Ok(local)
            },
            async { Err("fallback failed") },
            BUDGET,
            preferred,
        )
        .await
        .unwrap();
        assert!(selected.local);
        drop(selected);
        let failed = prefer_candidate(
            async {
                sleep(Duration::from_millis(10)).await;
                Err::<OwnedRoute, _>("local failed")
            },
            async { Err("original fallback failed") },
            BUDGET,
            preferred,
        )
        .await;
        assert!(matches!(failed, Err("original fallback failed")));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_selector_drops_pending_candidate_and_completed_fallback_once() {
        let local_drops = Arc::new(AtomicUsize::new(0));
        let fallback_drops = Arc::new(AtomicUsize::new(0));
        let local = route(true, &local_drops);
        let fallback = route(false, &fallback_drops);
        let mut selecting = Box::pin(prefer_candidate(
            async {
                sleep(Duration::from_secs(10)).await;
                Ok::<_, ()>(local)
            },
            async { Ok(fallback) },
            BUDGET,
            preferred,
        ));
        assert!(
            std::future::poll_fn(|context| {
                std::task::Poll::Ready(selecting.as_mut().poll(context))
            })
            .await
            .is_pending()
        );
        assert_eq!(local_drops.load(Ordering::SeqCst), 0);
        assert_eq!(fallback_drops.load(Ordering::SeqCst), 0);
        drop(selecting);
        assert_eq!(local_drops.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_drops.load(Ordering::SeqCst), 1);
    }
}
