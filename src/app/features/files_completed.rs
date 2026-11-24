//! Presentation of two authorized, current-owner completed snapshots.
//! The caller revalidates owner/attachment/permissions before supplying either
//! snapshot. This module never keeps an earlier completion as a fallback.
use centeral_sdk::folder_run::{
    CompletedFolderView, CompletedViewComparison, FolderActionCounts, compare_completed_views,
};
use centeral_sdk::managed_sync::ManagedSyncMode;
use centeral_sdk::native_folder_session::{NativeCompletedCheck, NativeCompletedPeerState};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Presentation {
    pub headline: &'static str,
    pub details: Vec<String>,
    pub(super) running_receipt_age: Option<Duration>,
    pub(super) sample: Option<(String, FolderActionCounts)>,
}

pub(crate) const LIMIT: &str =
    "These results are from the last reported syncs. Files may have changed since then.";

/// Ages belong to distinct observations. A peer-reported age is not measured
/// locally and must never be relabeled as an exact local completion time.
pub(crate) struct Observations<'a> {
    pub local: Option<&'a CompletedFolderView>,
    pub local_age: Option<Duration>,
    pub peer: Option<&'a CompletedFolderView>,
    pub peer_age_at_snapshot: Option<Duration>,
    pub query_elapsed: Option<Duration>,
    pub received: Option<Instant>,
}

pub(crate) fn presentation(observations: Observations<'_>, now: Instant) -> Presentation {
    let comparison = compare_completed_views(observations.local, observations.peer);
    // Inconsistent or future receipt time must not produce a completed claim.
    let ages = observations
        .local_age
        .zip(observations.peer_age_at_snapshot)
        .zip(observations.query_elapsed)
        .zip(
            observations
                .received
                .and_then(|received| now.checked_duration_since(received)),
        );
    let Some((((local_age, peer_age), _query_elapsed), receipt_age)) = ages else {
        return unavailable();
    };
    let headline = match comparison {
        CompletedViewComparison::Match => "Last completed syncs match",
        CompletedViewComparison::Differ => "Last completed syncs differ",
        CompletedViewComparison::Unavailable => return unavailable(),
    };
    let (Some(local), Some(peer)) = (observations.local, observations.peer) else {
        return unavailable();
    };
    Presentation {
        headline,
        sample: None,
        running_receipt_age: None,
        details: vec![
            format!(
                "This device: {} · completed {} ago",
                mode(local.mode),
                age(local_age)
            ),
            format!(
                "Other device: {} · completed {} before its report",
                mode(peer.mode),
                age(peer_age)
            ),
            format!("Report received {} ago", age(receipt_age)),
            LIMIT.into(),
        ],
    }
}

pub(super) fn native_presentation(
    report: &NativeCompletedCheck,
    actions: Option<FolderActionCounts>,
    received: Instant,
    now: Instant,
    label: &str,
) -> Presentation {
    match &report.peer {
        NativeCompletedPeerState::Running { peer_age_ms } => {
            let Some(receipt_age) = now.checked_duration_since(received) else {
                return unavailable();
            };
            let mut details = vec![format!("Checked device: {label}")];
            if let Some(local) = report
                .local
                .as_ref()
                .filter(|local| local.bundle == report.bundle && local.schema == 1)
                && let Some(local_age) = report
                    .local_age_ms
                    .and_then(|age| Duration::from_millis(age).checked_add(receipt_age))
            {
                details.push(format!(
                    "This device: {} · completed {} ago",
                    mode(local.mode),
                    age(local_age)
                ));
            }
            details.push(format!(
                "Running status recorded {} before its report",
                age(Duration::from_millis(*peer_age_ms))
            ));
            let sample = actions
                .filter(|counts| counts.handled <= counts.planned)
                .map(|counts| {
                    (
                        format!(
                            "native-peer-actions:{}:{}:{}:{}",
                            report.attachment_incarnation,
                            report.target.account_public_key,
                            report.target.device_id,
                            report.target.generation
                        ),
                        counts,
                    )
                });
            if sample.is_none() {
                details.push("Change counts are unavailable for the other device.".into());
            }
            Presentation {
                headline: "Other device reported a sync in progress",
                running_receipt_age: Some(receipt_age),
                sample,
                details,
            }
        }
        NativeCompletedPeerState::Completed { view, peer_age_ms } => {
            let mut shown = presentation(
                Observations {
                    local: report.local.as_ref(),
                    local_age: report.local_age_ms.and_then(|age| {
                        now.checked_duration_since(received)
                            .and_then(|elapsed| Duration::from_millis(age).checked_add(elapsed))
                    }),
                    peer: Some(view),
                    peer_age_at_snapshot: Some(Duration::from_millis(*peer_age_ms)),
                    query_elapsed: Some(Duration::from_millis(report.query_elapsed_ms)),
                    received: Some(received),
                },
                now,
            );
            shown.details.insert(0, format!("Checked device: {label}"));
            shown
        }
        NativeCompletedPeerState::Unavailable { .. } => {
            let mut shown = unavailable();
            shown.details.insert(0, format!("Checked device: {label}"));
            shown
        }
    }
}

pub(crate) fn unavailable() -> Presentation {
    Presentation {
        headline: "Comparison unavailable",
        sample: None,
        running_receipt_age: None,
        details: vec!["Completed reports are needed from both devices. A sync may still be running, or an app may not support reporting.".into()],
    }
}

fn mode(mode: ManagedSyncMode) -> &'static str {
    match mode {
        ManagedSyncMode::SendReceive => "Send and receive",
        ManagedSyncMode::SendOnly => "Send only",
        ManagedSyncMode::ReceiveOnly => "Receive only",
    }
}

fn age(age: Duration) -> String {
    let seconds = age.as_secs();
    match seconds {
        0 => "less than 1 sec".into(),
        1..=59 => format!("{seconds} sec"),
        60..=3599 => format!("{} min", seconds / 60),
        3600..=86399 => format!("{} hr", seconds / 3600),
        _ => format!("{} days", seconds / 86400),
    }
}

fn sample_label(counts: FolderActionCounts) -> String {
    if counts.planned == 0 {
        "The other device planned no file transfers or local deletions.".into()
    } else {
        format!(
            "{} of {} file transfers and local deletions completed when reported.",
            counts.handled, counts.planned
        )
    }
}

#[derive(Clone, Debug)]
pub(super) struct SampledStatus {
    headline: &'static str,
    counts: Option<FolderActionCounts>,
    received: Instant,
}

impl SampledStatus {
    pub(super) fn from_check(
        check: &centeral_sdk::native_folder_session::NativeFolderActionCheck,
        received: Instant,
    ) -> Option<Self> {
        // Compute from this check's own local/peer pair. Never compare an older
        // peer snapshot with the local snapshot of a later check.
        let report =
            native_presentation(&check.report, check.action_counts, received, received, "");
        let headline = match report.headline {
            "Other device reported a sync in progress" => "Reported syncing",
            "Last completed syncs match" => "Completed syncs matched",
            "Last completed syncs differ" => "Completed syncs differed",
            _ => return None,
        };
        Some(Self {
            headline,
            counts: report.sample.map(|(_, counts)| counts),
            received,
        })
    }

    pub(super) fn received(&self) -> Instant {
        self.received
    }

    pub(super) fn view<'a, Message: 'a>(&self, now: Instant) -> iced::Element<'a, Message> {
        use iced::widget::{column, text};
        let elapsed = now.saturating_duration_since(self.received);
        let headline = format!("{} · checked {} ago", self.headline, age(elapsed));
        let mut body = column![
            text(headline)
                .size(13)
                .wrapping(text::Wrapping::WordOrGlyph)
        ]
        .spacing(4);
        if let Some(counts) = self.counts {
            body = body.push(
                text(sample_label(counts))
                    .size(12)
                    .wrapping(text::Wrapping::WordOrGlyph),
            );
        }
        body.into()
    }
}

pub(crate) fn view<'a, Message: 'a>(
    report: Presentation,
    font_size: u32,
) -> iced::Element<'a, Message> {
    use iced::widget::{column, text};
    let heading_font = iced::Font {
        weight: iced::font::Weight::Medium,
        ..iced::Font::with_name("Space Grotesk")
    };
    let mut body = column![
        text(report.headline)
            .size(font_size as f32 + 4.0)
            .font(heading_font)
            .wrapping(text::Wrapping::WordOrGlyph)
    ]
    .spacing(8)
    .width(iced::Length::Fill);
    if let Some(receipt_age) = report.running_receipt_age {
        body = body.push(
            text(format!("Report received {} ago", age(receipt_age)))
                .size(font_size as f32)
                .width(iced::Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph),
        );
    }
    if let Some((key, counts)) = report.sample {
        let label = sample_label(counts);
        let mut sample = column![
            text(label.clone())
                .size(font_size as f32 + 2.0)
                .font(heading_font)
                .width(iced::Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph)
        ]
        .width(iced::Length::Fill)
        .spacing(4);
        if counts.planned > 0 {
            let fraction = counts.handled as f64 / counts.planned as f64;
            sample = sample.push(
                iced::widget::progress_bar(0.0..=1.0, fraction as f32)
                    .girth(8)
                    .style(|theme: &iced::Theme| iced::widget::progress_bar::Style {
                        bar: theme.extended_palette().background.strong.text.into(),
                        ..iced::widget::progress_bar::primary(theme)
                    }),
            );
        }
        body = body.push(crate::app::semantics_groups::text(
            key,
            iced_winit::accessibility::TextRole::Status,
            label,
            false,
            sample,
        ));
    }
    for detail in report.details {
        body = body.push(
            text(detail)
                .size(font_size as f32)
                .width(iced::Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph),
        );
    }
    body.into()
}

#[cfg(test)]
pub(crate) use tests::{running_check_fixture, running_report_fixture};

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::folder_run::FolderRunBundle;
    use centeral_sdk::protocol::{ResourceKey, ResourceKind, ResourceRecord};
    use std::collections::BTreeMap;

    fn completed(mode: ManagedSyncMode) -> CompletedFolderView {
        let set = "1".repeat(32);
        let records = [
            ("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue),
            ("entries", ResourceKind::AppendOnlyLog),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (role, kind))| ResourceRecord {
            key: ResourceKey {
                app_id: "com.smallthingz.centeralsync".into(),
                resource_id: format!("sync/{set}/{role}"),
            },
            display_name: "Owned folder".into(),
            kind,
            public_key: format!("{:064x}", index + 1),
            metadata: BTreeMap::from([("centeralsync.set_id".into(), set.clone())]),
        })
        .collect::<Vec<_>>();
        CompletedFolderView {
            bundle: FolderRunBundle::from_resources("com.smallthingz.centeralsync", &set, &records)
                .unwrap(),
            schema: 1,
            mode,
            checkpoint: [7; 32],
            logical_entries: 4,
        }
    }

    pub(crate) fn running_check_fixture() -> NativeCompletedCheck {
        let local = completed(ManagedSyncMode::SendReceive);
        NativeCompletedCheck {
            attachment_incarnation: "owned-running-sample".into(),
            bundle: local.bundle.clone(),
            target: centeral_sdk::native_folder_session::NativeFolderPeerTarget {
                account_public_key: "c".repeat(64),
                device_id: "d".repeat(64),
                generation: 1,
            },
            local: Some(local),
            local_age_ms: Some(10_000),
            peer: NativeCompletedPeerState::Running { peer_age_ms: 4_000 },
            query_elapsed_ms: 600,
        }
    }

    pub(crate) fn running_report_fixture() -> Presentation {
        let now = Instant::now();
        let report = running_check_fixture();
        assert_eq!(
            native_presentation(
                &report,
                None,
                now + Duration::from_secs(1),
                now,
                &report.target.device_id
            ),
            unavailable()
        );
        native_presentation(
            &report,
            None,
            now - Duration::from_secs(2),
            now,
            &report.target.device_id,
        )
    }

    #[test]
    fn running_file_actions_remain_distinct_from_a_completed_sync() {
        let now = Instant::now();
        let report = running_check_fixture();
        for (handled, planned, expected) in [
            (
                1,
                2,
                "1 of 2 file transfers and local deletions completed when reported.",
            ),
            (
                1,
                1,
                "1 of 1 file transfers and local deletions completed when reported.",
            ),
            (
                0,
                0,
                "The other device planned no file transfers or local deletions.",
            ),
        ] {
            let shown = native_presentation(
                &report,
                Some(FolderActionCounts { handled, planned }),
                now,
                now,
                &report.target.device_id,
            );
            assert_eq!(shown.headline, "Other device reported a sync in progress");
            assert_eq!(sample_label(shown.sample.unwrap().1), expected);
        }
    }

    #[test]
    fn completed_comparison_preserves_modes_and_three_distinct_ages() {
        let local = completed(ManagedSyncMode::SendOnly);
        let peer = completed(ManagedSyncMode::ReceiveOnly);
        let now = Instant::now();
        let received = now - Duration::from_secs(2);
        let shown = presentation(
            Observations {
                local: Some(&local),
                local_age: Some(Duration::from_secs(3)),
                peer: Some(&peer),
                peer_age_at_snapshot: Some(Duration::from_secs(4)),
                query_elapsed: Some(Duration::from_millis(600)),
                received: Some(received),
            },
            now,
        );
        assert_eq!(shown.headline, "Last completed syncs match");
        assert!(shown.details[0].contains("Send only · completed 3 sec ago"));
        assert!(shown.details[1].contains("Receive only · completed 4 sec before its report"));
        assert_eq!(shown.details[2], "Report received 2 sec ago");
        assert_eq!(shown.details[3], LIMIT);
    }

    #[test]
    fn missing_current_completion_or_receipt_never_resurrects_old_match() {
        let local = completed(ManagedSyncMode::SendReceive);
        let now = Instant::now();
        for peer in [None, Some(&local)] {
            let shown = presentation(
                Observations {
                    local: Some(&local),
                    local_age: Some(Duration::ZERO),
                    peer,
                    peer_age_at_snapshot: Some(Duration::ZERO),
                    query_elapsed: Some(Duration::ZERO),
                    received: Some(now + Duration::from_secs(1)),
                },
                now,
            );
            assert_eq!(shown, unavailable());
        }
        let mut incompatible = local.clone();
        incompatible.schema = 2;
        assert_eq!(
            presentation(
                Observations {
                    local: Some(&local),
                    local_age: Some(Duration::ZERO),
                    peer: Some(&incompatible),
                    peer_age_at_snapshot: Some(Duration::ZERO),
                    query_elapsed: Some(Duration::ZERO),
                    received: Some(now)
                },
                now
            ),
            unavailable()
        );
        incompatible.schema = 1;
        incompatible.checkpoint[0] ^= 1;
        assert_eq!(
            presentation(
                Observations {
                    local: Some(&local),
                    local_age: Some(Duration::ZERO),
                    peer: Some(&incompatible),
                    peer_age_at_snapshot: Some(Duration::ZERO),
                    query_elapsed: Some(Duration::ZERO),
                    received: Some(now)
                },
                now
            )
            .headline,
            "Last completed syncs differ"
        );
    }
}
