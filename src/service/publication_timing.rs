//! Test-only timing for the one opted-in publication scenario.
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(super) enum Stage {
    CreateGroupLock,
    SetAccessLock,
    SerializeAndWrite,
    FileSync,
    Rename,
    DirectorySync,
}

const LABELS: [&str; 6] = [
    "create_group_lock",
    "set_access_lock",
    "serialize_and_write",
    "file_sync",
    "rename",
    "directory_sync",
];

#[derive(Clone, Copy, Default)]
struct Row {
    attempts: u64,
    reached_end: u64,
    early_drop: u64,
    reached_end_elapsed: Duration,
    early_drop_elapsed: Duration,
    max_elapsed: Duration,
}

struct Probe {
    base: PathBuf,
    rows: Mutex<[Row; 6]>,
}

tokio::task_local! {
    static ACTIVE: Arc<Probe>;
}

struct Report(Arc<Probe>);

impl Drop for Report {
    fn drop(&mut self) {
        let rows = match self.0.rows.lock() {
            Ok(rows) => *rows,
            Err(_) => {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "large_acl_timing unavailable=poisoned"
                );
                return;
            }
        };
        let mut stderr = std::io::stderr().lock();
        for (label, row) in LABELS.iter().zip(rows) {
            let _ = writeln!(
                stderr,
                "large_acl_timing stage={} attempts={} reached_end={} early_drop={} reached_end_us={} early_drop_us={} max_us={}",
                label,
                row.attempts,
                row.reached_end,
                row.early_drop,
                row.reached_end_elapsed.as_micros(),
                row.early_drop_elapsed.as_micros(),
                row.max_elapsed.as_micros()
            );
        }
    }
}

pub(super) async fn observe(base: PathBuf, scenario: impl Future<Output = ()>) {
    let probe = Arc::new(Probe {
        base,
        rows: Mutex::new([Row::default(); 6]),
    });
    ACTIVE
        .scope(probe.clone(), async move {
            let _report = Report(probe);
            scenario.await;
        })
        .await;
}

pub(super) struct Span {
    probe: Arc<Probe>,
    stage: Stage,
    started: Instant,
    reached_end: bool,
}

pub(super) fn start(base: &Path, stage: Stage) -> Option<Span> {
    ACTIVE
        .try_with(|probe| {
            if probe.base != base {
                return None;
            }
            {
                let mut rows = probe.rows.lock().ok()?;
                let row = rows.get_mut(stage as usize)?;
                row.attempts = row.attempts.saturating_add(1);
            }
            Some(Span {
                probe: probe.clone(),
                stage,
                started: Instant::now(),
                reached_end: false,
            })
        })
        .ok()
        .flatten()
}

pub(super) fn finish(span: Option<Span>) {
    if let Some(mut span) = span {
        span.reached_end = true;
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        if let Ok(mut rows) = self.probe.rows.lock()
            && let Some(row) = rows.get_mut(self.stage as usize)
        {
            if self.reached_end {
                row.reached_end = row.reached_end.saturating_add(1);
                row.reached_end_elapsed = row.reached_end_elapsed.saturating_add(elapsed);
            } else {
                row.early_drop = row.early_drop.saturating_add(1);
                row.early_drop_elapsed = row.early_drop_elapsed.saturating_add(elapsed);
            }
            row.max_elapsed = row.max_elapsed.max(elapsed);
        }
    }
}
