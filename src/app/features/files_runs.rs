//! Session-local observations, never a claim that remote peers are up to date.
use super::{Message, State, SyncReport, SyncSet};
use centeralsync_core::{
    SyncEngine, SyncFileDirection, SyncFileProgress, SyncObservation, SyncPhase, SyncProgress,
};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, Default)]
pub(super) struct Activity(Arc<Mutex<Option<ObservedFolder>>>);

#[derive(Debug)]
struct ObservedFolder {
    token: Arc<()>,
    expected: Arc<SyncSet>,
    observation: Option<SyncObservation>,
}

impl Activity {
    fn enter<'a>(
        &self,
        set: &SyncSet,
        wake: Option<&'a mut futures::channel::mpsc::Sender<Message>>,
    ) -> ActivityGuard<'a> {
        let token = Arc::new(());
        if let Ok(mut current) = self.0.lock() {
            *current = Some(ObservedFolder {
                token: token.clone(),
                expected: Arc::new(set.clone()),
                observation: None,
            });
        }
        ActivityGuard {
            activity: self.clone(),
            token,
            wake,
        }
    }

    fn matches(&self, set: &SyncSet) -> bool {
        self.0.try_lock().is_ok_and(|current| {
            current
                .as_ref()
                .is_some_and(|active| active.expected.as_ref() == set)
        })
    }

    fn progress(&self, set: &SyncSet) -> Option<SyncProgress> {
        self.0.try_lock().ok().and_then(|current| {
            current
                .as_ref()
                .filter(|active| active.expected.as_ref() == set)
                .and_then(|active| active.observation.as_ref().map(|value| value.progress))
        })
    }
    fn observed_phase(&self) -> Option<(Arc<SyncSet>, SyncPhase)> {
        let current = self.0.try_lock().ok()?;
        let active = current.as_ref()?;
        Some((
            active.expected.clone(),
            active.observation.as_ref()?.progress.phase,
        ))
    }

    fn file(&self, set: &SyncSet) -> Option<SyncFileProgress> {
        self.0.try_lock().ok().and_then(|current| {
            current
                .as_ref()
                .filter(|active| active.expected.as_ref() == set)
                .and_then(|active| active.observation.as_ref()?.file.clone())
        })
    }
}

struct ActivityGuard<'a> {
    activity: Activity,
    token: Arc<()>,
    wake: Option<&'a mut futures::channel::mpsc::Sender<Message>>,
}

impl ActivityGuard<'_> {
    #[cfg(test)]
    fn update(&mut self, progress: SyncProgress) {
        self.update_observation(SyncObservation {
            progress,
            file: None,
        });
    }

    fn update_observation(&mut self, observation: SyncObservation) {
        // A snapshot holds this mutex only to copy a bounded value. Complete
        // phase/file clearing must not be dropped because a redraw overlaps it.
        // No lock is held across a callback, wake or await; poison fails closed.
        let changed = if let Ok(mut current) = self.activity.0.lock()
            && let Some(active) = current.as_mut()
            && Arc::ptr_eq(&active.token, &self.token)
            && active.observation.as_ref() != Some(&observation)
        {
            active.observation = Some(observation);
            true
        } else {
            false
        };
        if changed && let Some(wake) = &mut self.wake {
            let _ = wake.try_send(Message::SyncActivityChanged);
        }
    }
}

impl Drop for ActivityGuard<'_> {
    fn drop(&mut self) {
        let cleared = if let Ok(mut current) = self.activity.0.lock()
            && current
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&active.token, &self.token))
        {
            *current = None;
            true
        } else {
            false
        };
        // Future cancellation may have no Completed message; request a redraw too.
        // The slot, not delivery order, remains the source of activity truth.
        if cleared && let Some(wake) = &mut self.wake {
            let _ = wake.try_send(Message::SyncActivityChanged);
        }
    }
}

/// Wakes coalesce; losing a UI wake never cancels or delays the original work.
/// The guard clears on success, error or future drop, without touching a successor.
#[cfg(test)]
pub(super) async fn observe<T>(
    activity: &Activity,
    set: &SyncSet,
    output: &mut futures::channel::mpsc::Sender<Message>,
    work: impl std::future::Future<Output = T>,
) -> T {
    let mut guard = activity.enter(set, Some(output));
    if let Some(wake) = &mut guard.wake {
        let _ = wake.try_send(Message::SyncActivityChanged);
    }
    let result = work.await;
    drop(guard);
    result
}

/// The same original guard owns the observation callback and its fixed sender.
/// No channel clone, polling task or UI wake delivery is required by the engine.
pub(super) async fn sync(
    activity: &Activity,
    set: &SyncSet,
    output: &mut futures::channel::mpsc::Sender<Message>,
    engine: &mut SyncEngine,
    owners: &super::native_runs::Owners,
    context: &super::Context,
    completed: &mut Vec<super::native_runs::FinishedRun>,
) -> centeralsync_core::Result<SyncReport> {
    let mut guard = activity.enter(set, Some(output));
    if let Some(wake) = &mut guard.wake {
        let _ = wake.try_send(Message::SyncActivityChanged);
    }
    engine.clear_native_folder_session();
    let execution = owners.begin(context, set, engine.application_id()).await?;
    if let Some(execution) = execution {
        execution.route(engine);
        let result = engine
            .sync_expected_observed_completion(set, &mut |observation| {
                guard.update_observation(observation)
            })
            .await;
        let completion = result
            .as_ref()
            .ok()
            .and_then(|result| result.completed.clone());
        completed.push(super::native_runs::FinishedRun {
            guard: execution,
            completion,
        });
        result.map(|result| result.report)
    } else {
        engine
            .sync_expected_observed_files(set, &mut |observation| {
                guard.update_observation(observation)
            })
            .await
    }
}

fn current_run_attachment(state: &State, set: &SyncSet) -> bool {
    included_in_current_run(state, set)
        && state.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.account_id == set.account_id
                && snapshot
                    .sets
                    .iter()
                    .filter(|row| row.id == set.id)
                    .eq(std::iter::once(set))
        })
}

pub(super) fn executing_current_folder(state: &State, set: &SyncSet) -> bool {
    current_run_attachment(state, set)
        && state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.activity.matches(set))
}

pub(super) fn active_folder_status(state: &State) -> Option<String> {
    let (set, phase) = state.pending.as_ref()?.activity.observed_phase()?;
    if !current_run_attachment(state, &set) {
        return None;
    }
    let same_name = || {
        state
            .snapshot
            .iter()
            .flat_map(|snapshot| &snapshot.sets)
            .filter(|row| {
                row.account_id == set.account_id && row.name == set.name && row.id != set.id
            })
    };
    let phase = phase_label(phase);
    if same_name().next().is_none() {
        return Some(format!("{} · {phase} on this device", set.name));
    }
    let label = super::short_id(&set.id);
    if same_name().any(|row| super::short_id(&row.id) == label) {
        return None;
    }
    Some(format!("{} ({label}) · {phase} on this device", set.name))
}

#[derive(Clone, Debug)]
pub(super) struct Run {
    pub(super) expected: SyncSet,
    pub(super) observed: Option<SyncSet>,
    pub(super) result: Result<SyncReport, String>,
}

fn matches_current(state: &State, run: &Run) -> bool {
    let Some(context) = &state.context else {
        return false;
    };
    let Some(snapshot) = &state.snapshot else {
        return false;
    };
    let Some(observed) = &run.observed else {
        return false;
    };
    snapshot.account_id.as_deref() == Some(context.account_id.as_str())
        && run.expected.account_id.as_deref() == Some(context.account_id.as_str())
        && run.expected.enabled
        && run.expected.same_attachment_configuration(observed)
        && run.expected.resource_creation_pending == observed.resource_creation_pending
        && snapshot.sets.iter().any(|current| current == observed)
}

/// Called only after the exact ticket and current Provider context are accepted.
pub(super) fn record(state: &mut State, targets: &[SyncSet], completed: Vec<Run>) {
    let previous = std::mem::take(&mut state.last_runs);
    state.last_runs = previous
        .into_iter()
        .filter(|run| {
            !targets.iter().any(|target| target.id == run.expected.id)
                && matches_current(state, run)
        })
        .collect();
    for run in completed {
        if targets.contains(&run.expected) && matches_current(state, &run) {
            state
                .last_runs
                .retain(|old| old.expected.id != run.expected.id);
            state.last_runs.push(run);
        }
    }
}

fn included_in_current_run(state: &State, set: &SyncSet) -> bool {
    state.pending.as_ref().is_some_and(|pending| {
        state.context.as_ref() == Some(&pending.ticket.context)
            && pending
                .sync_targets
                .iter()
                .any(|target| target == set && target.enabled)
            && set.account_id.as_deref() == Some(pending.ticket.context.account_id.as_str())
    })
}

fn current_run<'a>(state: &'a State, set: &SyncSet) -> Option<&'a Run> {
    if included_in_current_run(state, set) {
        return None;
    }
    state
        .last_runs
        .iter()
        .find(|run| run.observed.as_ref() == Some(set) && matches_current(state, run))
}

pub(super) fn needs_review(state: &State, set: &SyncSet) -> bool {
    current_run(state, set).is_some_and(|run| run.result.is_err())
}

pub(super) fn no_changes(report: &SyncReport) -> bool {
    report.uploaded == 0
        && report.downloaded == 0
        && report.deleted_local == 0
        && report.deleted_remote == 0
        && report.conflicts == 0
        && report.preserved_local.is_empty()
}

pub(super) fn single_unchanged_folder_visible(state: &State, targets: &[SyncSet]) -> bool {
    let [target] = targets else { return false };
    let Some([folder]) = state
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.sets.as_slice())
    else {
        return false;
    };
    current_run(state, folder)
        .is_some_and(|run| &run.expected == target && run.result.as_ref().is_ok_and(no_changes))
}

pub(super) const FAILED_RUN_LABEL: &str = "Last sync failed";

fn phase_label(phase: SyncPhase) -> &'static str {
    match phase {
        SyncPhase::Preparing => "Preparing to sync",
        SyncPhase::CheckingChanges => "Checking shared changes",
        SyncPhase::Scanning => "Scanning this folder",
        SyncPhase::Comparing => "Comparing changes",
        SyncPhase::Uploading => "Sending changes",
        SyncPhase::Downloading => "Receiving changes",
        SyncPhase::Applying => "Applying changes",
        SyncPhase::Finalizing => "Finishing sync",
    }
}

pub(super) fn summary(state: &State, set: &SyncSet) -> Option<String> {
    if executing_current_folder(state, set) {
        if let Some(progress) = state
            .pending
            .as_ref()
            .and_then(|pending| pending.activity.progress(set))
        {
            let phase = phase_label(progress.phase);
            return Some(match progress.planned_changes {
                Some(total) => format!(
                    "{phase} · {} of {total} local changes",
                    progress.completed_changes
                ),
                None => format!("{phase} on this device"),
            });
        }
        return Some("Syncing on this device".into());
    }
    if included_in_current_run(state, set) {
        return Some("Included in the current sync run".into());
    }
    Some(match &current_run(state, set)?.result {
        Ok(report) if report.conflicts > 0 => format!(
            "Last run (this session): completed with {} conflict{}",
            report.conflicts,
            if report.conflicts == 1 { "" } else { "s" },
        ),
        Ok(report) if no_changes(report) => "Last sync on this device found no changes".into(),
        Ok(report)
            if !report.preserved_local.is_empty()
                && report.uploaded == 0
                && report.downloaded == 0
                && report.deleted_local == 0
                && report.deleted_remote == 0 =>
        {
            "Last run (this session): preserved copies need review".into()
        }
        Ok(report) => {
            let changes = |count: u128, direction: &str| {
                format!(
                    "{count} {direction} change{}",
                    if count == 1 { "" } else { "s" }
                )
            };
            let outgoing = report.uploaded as u128 + report.deleted_remote as u128;
            let incoming = report.downloaded as u128 + report.deleted_local as u128;
            format!(
                "Last run (this session): {} · {}",
                changes(outgoing, "outgoing"),
                changes(incoming, "incoming"),
            )
        }
        Err(_) => format!("{FAILED_RUN_LABEL} in this session"),
    })
}

/// Only the original executing attachment may expose its relative file detail.
pub(super) fn file_summary(state: &State, set: &SyncSet) -> Option<String> {
    if !executing_current_folder(state, set) {
        return None;
    }
    let file = state.pending.as_ref()?.activity.file(set)?;
    let direction = match file.direction {
        SyncFileDirection::Upload => "Sending",
        SyncFileDirection::Download => "Receiving",
    };
    Some(format!(
        "{direction} {} · {} of {} for this file",
        file.relative_path,
        payload_bytes(file.observed_bytes),
        payload_bytes(file.expected_size)
    ))
}

fn payload_bytes(bytes: u64) -> String {
    if bytes >= 1024_u64.pow(4) {
        format!("{:.1} TiB", bytes as f64 / 1024_f64.powi(4))
    } else if bytes >= 1024_u64.pow(3) {
        format!("{:.1} GiB", bytes as f64 / 1024_f64.powi(3))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

pub(super) fn successful_report<'a>(state: &'a State, set: &SyncSet) -> Option<&'a SyncReport> {
    current_run(state, set)?.result.as_ref().ok()
}

pub(super) fn details(state: &State, set: &SyncSet) -> Option<String> {
    Some(match &current_run(state, set)?.result {
        Ok(report) => {
            let mut detail = format!(
                "Last run this session completed.\nUploaded: {}\nDownloaded: {}\nLocal deletions: {}\nRemote deletions: {}\nConflicts: {}",
                report.uploaded,
                report.downloaded,
                report.deleted_local,
                report.deleted_remote,
                report.conflicts,
            );
            if !report.preserved_local.is_empty() {
                detail.push_str("\nPreserved local copies recorded by this run:\n");
                detail.push_str(&report.preserved_local.join("\n"));
            }
            detail
        }
        Err(error) => error.clone(),
    })
}

/// Retain the production observation guard for the existing presentation fixture.
/// No engine future or filesystem operation is started.
#[cfg(test)]
pub(crate) struct OperationalActivityRenderGuard(ActivityGuard<'static>);

#[cfg(test)]
impl OperationalActivityRenderGuard {
    pub(crate) fn update(&mut self, progress: SyncProgress) {
        self.0.update(progress);
    }
    pub(crate) fn update_observation(&mut self, observation: SyncObservation) {
        self.0.update_observation(observation);
    }
}

#[cfg(test)]
pub(crate) fn operational_activity_render_guard(
    state: &State,
) -> (OperationalActivityRenderGuard, SyncSet) {
    let pending = state.pending.as_ref().expect("admitted renderer run");
    assert_eq!(pending.sync_targets.len(), 1);
    let expected = &pending.sync_targets[0];
    let guard: ActivityGuard<'static> = pending.activity.enter(expected, None);
    assert!(executing_current_folder(state, expected));
    (OperationalActivityRenderGuard(guard), expected.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::features::files::{self, Completion, Message, Outcome};

    fn file_observation(progress: SyncProgress, bytes: u64) -> SyncObservation {
        SyncObservation {
            progress,
            file: Some(SyncFileProgress {
                relative_path: "Camera/report.zip".into(),
                direction: SyncFileDirection::Upload,
                observed_bytes: bytes,
                expected_size: 20 * 1024 * 1024,
            }),
        }
    }

    fn ready() -> State {
        files::tests::ready()
    }

    fn admit(state: &mut State, targets: Vec<SyncSet>) -> files::Ticket {
        let ticket = files::admit(state, "Syncing folders", false).unwrap();
        state.pending.as_mut().unwrap().sync_targets = targets;
        ticket
    }

    fn outcome(state: &State, completed: Vec<Run>) -> Outcome {
        Outcome {
            refresh_failed: false,
            snapshot: state.snapshot.clone().unwrap(),
            completion: Completion::Refresh,
            notice: None,
            error: None,
            sync_runs: completed,
        }
    }

    #[test]
    fn actual_per_folder_results_require_the_admitted_target_and_current_snapshot() {
        let mut state = ready();
        let first = state.snapshot.as_ref().unwrap().sets[0].clone();
        let mut second = first.clone();
        second.id = "2".repeat(32);
        second.name = "Camera uploads".into();
        second.local_root = "/unused/camera".into();
        state.snapshot.as_mut().unwrap().sets.push(second.clone());
        let ticket = admit(&mut state, vec![first.clone(), second.clone()]);
        assert_eq!(
            summary(&state, &first).as_deref(),
            Some("Included in the current sync run")
        );
        assert!(details(&state, &first).is_none());
        let report = SyncReport {
            uploaded: 2,
            downloaded: 3,
            deleted_local: 1,
            deleted_remote: 4,
            conflicts: 1,
            preserved_local: vec!["/unused/preserved".into()],
        };
        let mut first_observed = first.clone();
        first_observed.last_sync_ms = Some(17);
        first_observed.preserved_copies = report.preserved_local.clone();
        state.snapshot.as_mut().unwrap().sets[0] = first_observed.clone();
        let success = Run {
            expected: first.clone(),
            observed: Some(first_observed.clone()),
            result: Ok(report),
        };
        let failure = Run {
            expected: second.clone(),
            observed: Some(second.clone()),
            result: Err("owned injected failure\nAdditional error detail kept verbatim.".into()),
        };
        let completed = outcome(&state, vec![success, failure]);
        assert_eq!(
            files::update(&mut state, Message::Completed(ticket, Ok(completed))).units(),
            0
        );
        assert_eq!(
            summary(&state, &first_observed).as_deref(),
            Some("Last run (this session): completed with 1 conflict")
        );
        assert_eq!(
            summary(&state, &second).as_deref(),
            Some("Last sync failed in this session")
        );
        assert!(
            !needs_review(&state, &first_observed),
            "successful conflict history is not a failed run"
        );
        assert!(needs_review(&state, &second));
        assert_eq!(
            details(&state, &first_observed).as_deref(),
            Some(
                "Last run this session completed.\nUploaded: 2\nDownloaded: 3\nLocal deletions: 1\nRemote deletions: 4\nConflicts: 1\nPreserved local copies recorded by this run:\n/unused/preserved"
            )
        );
        assert_eq!(
            details(&state, &second).as_deref(),
            Some("owned injected failure\nAdditional error detail kept verbatim.")
        );
        state.snapshot.as_mut().unwrap().sets[1].local_root = "/replacement/attachment".into();
        assert!(
            !needs_review(&state, &second),
            "an old attachment failure cannot label a replacement"
        );
        state.snapshot.as_mut().unwrap().sets[1] = second.clone();
        assert!(needs_review(&state, &second));

        for (report, expected_summary) in [
            (
                SyncReport {
                    deleted_local: 1,
                    deleted_remote: 1,
                    ..SyncReport::default()
                },
                "Last run (this session): 1 outgoing change · 1 incoming change",
            ),
            (
                SyncReport {
                    uploaded: 2,
                    downloaded: 3,
                    deleted_local: 1,
                    deleted_remote: 4,
                    ..SyncReport::default()
                },
                "Last run (this session): 6 outgoing changes · 4 incoming changes",
            ),
        ] {
            record(
                &mut state,
                std::slice::from_ref(&first_observed),
                vec![Run {
                    expected: first_observed.clone(),
                    observed: Some(first_observed.clone()),
                    result: Ok(report),
                }],
            );
            assert_eq!(
                summary(&state, &first_observed).as_deref(),
                Some(expected_summary)
            );
        }

        // A refreshed configuration change removes attribution; toggling it back
        // later cannot resurrect the old observation after an accepted refresh.
        state.snapshot.as_mut().unwrap().sets[0].mode = centeralsync_core::SyncMode::SendOnly;
        assert!(summary(&state, &first_observed).is_none());
        assert!(details(&state, &first_observed).is_none());
        let refresh = files::admit(&mut state, "Refreshing folders", false).unwrap();
        let refreshed = outcome(&state, Vec::new());
        drop(files::update(
            &mut state,
            Message::Completed(refresh, Ok(refreshed)),
        ));
        state.snapshot.as_mut().unwrap().sets[0] = first_observed.clone();
        assert!(summary(&state, &first_observed).is_none());
        assert!(details(&state, &first_observed).is_none());
        assert!(needs_review(&state, &second));
        let mut replacement = state.context.clone().unwrap();
        replacement.generation += 1;
        drop(files::set_context(&mut state, Some(replacement)));
        assert!(
            !needs_review(&state, &second),
            "replacement context retires the original failure"
        );
    }

    #[test]
    fn stale_provider_ticket_and_unadmitted_results_never_relabel_a_folder() {
        let mut state = ready();
        let expected = state.snapshot.as_ref().unwrap().sets[0].clone();
        let run = Run {
            expected: expected.clone(),
            observed: Some(expected.clone()),
            result: Ok(SyncReport::default()),
        };
        let ticket = admit(&mut state, vec![expected.clone()]);
        let mut stale = ticket.clone();
        stale.sequence += 1;
        let completion = outcome(&state, vec![run.clone()]);
        assert_eq!(
            files::update(&mut state, Message::Completed(stale, Ok(completion))).units(),
            0
        );
        assert!(state.last_runs.is_empty());
        assert!(state.pending.is_some());

        let mut forged_target = run.clone();
        forged_target.expected.local_root = "/different/attachment".into();
        let completion = outcome(&state, vec![forged_target]);
        drop(files::update(
            &mut state,
            Message::Completed(ticket, Ok(completion)),
        ));
        assert!(summary(&state, &expected).is_none());

        record(
            &mut state,
            std::slice::from_ref(&expected),
            vec![run.clone()],
        );
        assert!(summary(&state, &expected).is_some());
        let ticket = admit(&mut state, vec![expected.clone()]);
        let completion = outcome(&state, vec![run]);
        let mut replacement = state.context.clone().unwrap();
        replacement.generation += 1;
        drop(files::set_context(&mut state, Some(replacement)));
        drop(files::update(
            &mut state,
            Message::Completed(ticket, Ok(completion)),
        ));
        assert!(state.last_runs.is_empty());
        assert!(summary(&state, &expected).is_none());
        assert!(details(&state, &expected).is_none());
    }

    #[test]
    fn unchanged_automatic_sync_uses_the_current_folder_row_without_a_second_notice() {
        for (prior_auto_result, background, refresh_failed, conflicts, preserves_copy) in [
            (false, true, false, 0, false),
            (true, true, false, 0, false),
            (false, false, false, 0, false),
            (false, true, true, 0, false),
            (false, true, false, 1, false),
            (false, true, false, 0, true),
        ] {
            let mut state = ready();
            let folder = state.snapshot.as_ref().unwrap().sets[0].clone();
            if prior_auto_result {
                let ticket = admit(&mut state, vec![folder.clone()]);
                state.pending.as_mut().unwrap().background = Some(files::BackgroundOperation::Sync);
                let report = SyncReport {
                    downloaded: 1,
                    ..SyncReport::default()
                };
                let notice = files::sync_result_notice(1, &report, false);
                let mut completion = outcome(
                    &state,
                    vec![Run {
                        expected: folder.clone(),
                        observed: Some(folder.clone()),
                        result: Ok(report),
                    }],
                );
                completion.notice = Some(notice.clone());
                drop(files::update(
                    &mut state,
                    Message::Completed(ticket, Ok(completion)),
                ));
                assert_eq!(state.notice.as_deref(), Some(notice.as_str()));
            }
            let ticket = admit(&mut state, vec![folder.clone()]);
            if background {
                state.pending.as_mut().unwrap().background = Some(files::BackgroundOperation::Sync);
            }
            let report = SyncReport {
                conflicts,
                preserved_local: if preserves_copy {
                    vec!["/unused/preserved".into()]
                } else {
                    Vec::new()
                },
                ..SyncReport::default()
            };
            let notice = files::sync_result_notice(1, &report, false);
            let run = Run {
                expected: folder.clone(),
                observed: Some(folder.clone()),
                result: Ok(report),
            };
            let mut completion = outcome(&state, vec![run]);
            completion.notice = Some(notice.clone());
            completion.refresh_failed = refresh_failed;
            drop(files::update(
                &mut state,
                Message::Completed(ticket, Ok(completion)),
            ));
            if !prior_auto_result
                && background
                && !refresh_failed
                && conflicts == 0
                && !preserves_copy
            {
                assert!(state.notice.is_none());
                assert_eq!(
                    summary(&state, &folder).as_deref(),
                    Some("Last sync on this device found no changes")
                );
                assert!(details(&state, &folder).unwrap().contains("Uploaded: 0"));
            } else {
                assert_eq!(state.notice.as_deref(), Some(notice.as_str()));
                if preserves_copy {
                    assert_eq!(
                        summary(&state, &folder).as_deref(),
                        Some("Last run (this session): preserved copies need review")
                    );
                }
            }
        }
    }

    #[test]
    fn unavailable_refresh_and_failed_unstarted_run_clear_old_attribution() {
        let mut state = ready();
        let expected = state.snapshot.as_ref().unwrap().sets[0].clone();
        let run = Run {
            expected: expected.clone(),
            observed: Some(expected.clone()),
            result: Ok(SyncReport::default()),
        };
        record(
            &mut state,
            std::slice::from_ref(&expected),
            vec![run.clone()],
        );
        assert!(summary(&state, &expected).is_some());
        assert_eq!(
            summary(&state, &expected).as_deref(),
            Some("Last sync on this device found no changes")
        );
        let ticket = admit(&mut state, vec![expected.clone()]);
        drop(files::update(
            &mut state,
            Message::Completed(ticket, Err("engine could not open".into())),
        ));
        assert!(summary(&state, &expected).is_none());
        assert!(details(&state, &expected).is_none());
        let ticket = admit(&mut state, vec![expected.clone()]);
        let mut completion = outcome(&state, vec![run]);
        completion.refresh_failed = true;
        completion.notice = Some("Known local operation finished".into());
        drop(files::update(
            &mut state,
            Message::Completed(ticket, Ok(completion)),
        ));
        assert!(state.snapshot.is_none());
        assert!(state.last_runs.is_empty());
        assert_eq!(
            state.notice.as_deref(),
            Some("Known local operation finished")
        );
        assert!(summary(&state, &expected).is_none());
    }
    #[test]
    fn local_activity_requires_original_context_target_and_current_attachment() {
        let mut state = ready();
        let first = state.snapshot.as_ref().unwrap().sets[0].clone();
        let mut second = first.clone();
        second.id = "2".repeat(32);
        state.snapshot.as_mut().unwrap().sets.push(second.clone());
        let _ticket = admit(&mut state, vec![first.clone(), second.clone()]);
        let activity = state.pending.as_ref().unwrap().activity.clone();
        let mut active = activity.enter(&first, None);
        assert_eq!(
            summary(&state, &first).as_deref(),
            Some("Syncing on this device")
        );
        active.update(SyncProgress {
            phase: SyncPhase::Scanning,
            completed_changes: 0,
            planned_changes: None,
        });
        assert_eq!(
            summary(&state, &first).as_deref(),
            Some("Scanning this folder on this device")
        );
        active.update_observation(file_observation(
            SyncProgress {
                phase: SyncPhase::Uploading,
                completed_changes: 0,
                planned_changes: Some(2),
            },
            4 * 1024 * 1024,
        ));
        assert_eq!(
            file_summary(&state, &first).as_deref(),
            Some("Sending Camera/report.zip · 4.0 MiB of 20.0 MiB for this file")
        );
        assert!(file_summary(&state, &second).is_none());
        for (unit, label) in [(1024_u64.pow(3), "GiB"), (1024_u64.pow(4), "TiB")] {
            active.update_observation(SyncObservation {
                progress: SyncProgress {
                    phase: SyncPhase::Downloading,
                    completed_changes: 0,
                    planned_changes: Some(2),
                },
                file: Some(SyncFileProgress {
                    relative_path: "Camera/archive.bin".into(),
                    direction: SyncFileDirection::Download,
                    observed_bytes: unit + unit / 2,
                    expected_size: 2 * unit,
                }),
            });
            assert_eq!(
                file_summary(&state, &first),
                Some(format!(
                    "Receiving Camera/archive.bin · 1.5 {label} of 2.0 {label} for this file"
                ))
            );
            assert!(file_summary(&state, &second).is_none());
        }
        state.context.as_mut().unwrap().generation += 1;
        assert!(file_summary(&state, &first).is_none());
        state.context.as_mut().unwrap().generation -= 1;
        active.update(SyncProgress {
            phase: SyncPhase::Finalizing,
            completed_changes: 2,
            planned_changes: Some(2),
        });
        assert!(
            file_summary(&state, &first).is_none(),
            "finalizing clears prior file detail"
        );
        assert_eq!(
            summary(&state, &first).as_deref(),
            Some("Finishing sync · 2 of 2 local changes")
        );
        assert!(
            current_run(&state, &first).is_none(),
            "a full payload count does not complete a run"
        );
        assert_eq!(
            summary(&state, &second).as_deref(),
            Some("Included in the current sync run")
        );
        let original_context = state.context.clone().unwrap();
        state.context.as_mut().unwrap().generation += 1;
        assert!(!executing_current_folder(&state, &first));
        state.context = Some(original_context.clone());
        state.context.as_mut().unwrap().account_id = "another-account".into();
        assert!(!executing_current_folder(&state, &first));
        state.context = Some(original_context.clone());
        state.context.as_mut().unwrap().endpoint.port ^= 1;
        assert!(!executing_current_folder(&state, &first));
        state.context = Some(original_context.clone());
        state.context.as_mut().unwrap().config_dir = "/another-profile".into();
        assert!(!executing_current_folder(&state, &first));
        state.context = Some(original_context);
        let original_snapshot = state.snapshot.clone().unwrap();
        state.snapshot.as_mut().unwrap().sets[0].local_root = "/replacement".into();
        assert!(!executing_current_folder(&state, &first));
        state.snapshot = Some(original_snapshot.clone());
        state.snapshot.as_mut().unwrap().account_id = Some("another-account".into());
        assert!(!executing_current_folder(&state, &first));
        state.snapshot = Some(original_snapshot.clone());
        state.snapshot.as_mut().unwrap().sets[0].enabled = false;
        assert!(!executing_current_folder(&state, &first));
        state.snapshot = Some(original_snapshot.clone());
        state.snapshot.as_mut().unwrap().sets[0].mode = match first.mode {
            centeralsync_core::SyncMode::ReceiveOnly => centeralsync_core::SyncMode::SendOnly,
            _ => centeralsync_core::SyncMode::ReceiveOnly,
        };
        assert!(!executing_current_folder(&state, &first));
        state.snapshot = Some(original_snapshot.clone());
        state.snapshot.as_mut().unwrap().sets.push(first.clone());
        assert!(!executing_current_folder(&state, &first));
        state.snapshot = Some(original_snapshot);
        state.pending.as_mut().unwrap().sync_targets = vec![second.clone()];
        assert!(!executing_current_folder(&state, &first));
        state
            .pending
            .as_mut()
            .unwrap()
            .sync_targets
            .push(first.clone());
        drop(active);
        assert_eq!(
            summary(&state, &first).as_deref(),
            Some("Included in the current sync run")
        );
    }

    #[test]
    fn local_activity_completion_and_late_wakes_never_revive_or_clear_successor() {
        let mut state = ready();
        let set = state.snapshot.as_ref().unwrap().sets[0].clone();
        let ticket = admit(&mut state, vec![set.clone()]);
        let old_activity = state.pending.as_ref().unwrap().activity.clone();
        let old = old_activity.enter(&set, None);
        let completed = outcome(
            &state,
            vec![Run {
                expected: set.clone(),
                observed: Some(set.clone()),
                result: Ok(SyncReport {
                    uploaded: 2,
                    ..SyncReport::default()
                }),
            }],
        );
        let _ = files::update(
            &mut state,
            Message::Completed(ticket.clone(), Ok(completed)),
        );
        assert_eq!(
            summary(&state, &set).as_deref(),
            Some("Last run (this session): 2 outgoing changes · 0 incoming changes")
        );
        let next = admit(&mut state, vec![set.clone()]);
        let activity = state.pending.as_ref().unwrap().activity.clone();
        let active = activity.enter(&set, None);
        drop(old);
        let _ = files::update(&mut state, Message::SyncActivityChanged);
        let _ = files::update(
            &mut state,
            Message::Completed(ticket, Err("late failure".into())),
        );
        assert_eq!(state.pending.as_ref().unwrap().ticket, next);
        assert!(executing_current_folder(&state, &set));
        let _ = files::update(
            &mut state,
            Message::Completed(next, Err("current failure".into())),
        );
        drop(active);
        let _ = files::update(&mut state, Message::SyncActivityChanged);
        assert!(!executing_current_folder(&state, &set));
        assert_eq!(state.error.as_deref(), Some("current failure"));
    }

    #[test]
    fn local_activity_future_drop_and_old_guard_leave_no_false_live_observation() {
        use futures::{FutureExt, StreamExt};
        use std::future::Future;
        let state = ready();
        let set = state.snapshot.as_ref().unwrap().sets[0].clone();
        let activity = Activity::default();
        let (mut output, mut receiver) = futures::channel::mpsc::channel(1);
        let mut work = Box::pin(observe(
            &activity,
            &set,
            &mut output,
            futures::future::pending::<()>(),
        ));
        let waker = futures::task::noop_waker();
        let mut context = std::task::Context::from_waker(&waker);
        assert!(work.as_mut().poll(&mut context).is_pending());
        assert!(activity.matches(&set));
        assert!(matches!(
            receiver.next().now_or_never(),
            Some(Some(Message::SyncActivityChanged))
        ));
        drop(work);
        assert!(!activity.matches(&set));
        assert!(
            matches!(
                receiver.next().now_or_never(),
                Some(Some(Message::SyncActivityChanged))
            ),
            "future cancellation requests a redraw without needing Completed"
        );
        let mut old = activity.enter(&set, None);
        old.update(SyncProgress {
            phase: SyncPhase::Finalizing,
            completed_changes: 1,
            planned_changes: Some(1),
        });
        let mut current = activity.enter(&set, None);
        let scanning = SyncProgress {
            phase: SyncPhase::Scanning,
            completed_changes: 0,
            planned_changes: None,
        };
        current.update(scanning);
        old.update_observation(file_observation(
            SyncProgress {
                phase: SyncPhase::Uploading,
                completed_changes: 0,
                planned_changes: Some(2),
            },
            4 * 1024 * 1024,
        ));
        assert!(
            activity.file(&set).is_none(),
            "an old owner cannot republish a file"
        );
        assert_eq!(
            activity.progress(&set),
            Some(scanning),
            "a late original observer cannot update its successor"
        );
        drop(old);
        assert!(activity.matches(&set));
        current.update_observation(file_observation(scanning, 0));
        assert!(activity.file(&set).is_some());
        drop(current);
        assert!(!activity.matches(&set));
        assert!(activity.file(&set).is_none());
        let _ = std::panic::catch_unwind(|| {
            let _held = activity.0.lock().unwrap();
            panic!("owned test poison");
        });
        let poisoned = activity.enter(&set, None);
        assert!(!activity.matches(&set));
        drop(poisoned);
    }

    #[test]
    fn local_activity_wake_backpressure_or_closed_receiver_never_skips_work() {
        use futures::{FutureExt, StreamExt};
        let state = ready();
        let set = state.snapshot.as_ref().unwrap().sets[0].clone();
        let activity = Activity::default();
        let (mut output, mut receiver) = futures::channel::mpsc::channel(1);
        while output.try_send(Message::SyncActivityChanged).is_ok() {}
        {
            let mut active = activity.enter(&set, Some(&mut output));
            for completed_changes in 0..32 {
                active.update_observation(file_observation(
                    SyncProgress {
                        phase: SyncPhase::Uploading,
                        completed_changes,
                        planned_changes: Some(32),
                    },
                    completed_changes as u64 * 256 * 1024,
                ));
            }
            assert_eq!(
                activity.progress(&set).unwrap().completed_changes,
                31,
                "full wake queue must not prevent the latest local observation"
            );
            assert_eq!(activity.file(&set).unwrap().observed_bytes, 31 * 256 * 1024);
            active.update(SyncProgress {
                phase: SyncPhase::Applying,
                completed_changes: 31,
                planned_changes: Some(32),
            });
            assert!(
                activity.file(&set).is_none(),
                "full wake queue cannot retain finished file detail"
            );
        }
        let result = observe(&activity, &set, &mut output, async {
            assert!(activity.matches(&set));
            Err::<(), _>("actual engine error")
        })
        .now_or_never()
        .expect("ready work must not wait for a UI wake");
        assert_eq!(result, Err("actual engine error"));
        assert!(!activity.matches(&set));
        for _ in 0..32 {
            assert_eq!(
                observe(&activity, &set, &mut output, async { 17 })
                    .now_or_never()
                    .expect("ready work must not wait for a UI wake"),
                17
            );
        }
        let mut queued = 0;
        while let Some(Some(message)) = receiver.next().now_or_never() {
            assert!(matches!(message, Message::SyncActivityChanged));
            queued += 1;
        }
        assert!(
            queued <= 2,
            "one buffer slot plus one fixed sender slot, not one slot per folder"
        );
        assert!(!activity.matches(&set));
        drop(receiver);
        let result = observe(&activity, &set, &mut output, async {
            assert!(activity.matches(&set));
            17
        })
        .now_or_never()
        .expect("ready work must not wait for a UI wake");
        assert_eq!(result, 17);
        assert!(!activity.matches(&set));
    }
}
