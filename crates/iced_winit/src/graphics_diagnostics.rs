//! Explicit, bounded observations of the current compositor. Never selects one.
#![forbid(unsafe_code)]

use std::fmt::{self, Write as _};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::core::window;
use crate::graphics::{Viewport, compositor};

const RECORD_BYTES: usize = 2048;
const STOP_RESERVE: usize = 256;
const MAX_BYTES: usize = 64 * 1024;
const MAX_EVENTS: usize = 128;
const MAX_DURATION: Duration = Duration::from_secs(30);
static ENABLED: AtomicBool = AtomicBool::new(false);
static COLLECTOR: OnceLock<Mutex<Collector<io::Stderr>>> = OnceLock::new();
static LOGGER: GraphicsLogger = GraphicsLogger;

/// Ends collection when the explicitly opted-in application run returns.
#[must_use]
pub struct Guard;

/// Enables one bounded collection into the caller's existing stderr stream.
/// A pre-existing logger is never replaced. No environment variables are read.
pub fn enable() -> Option<Guard> {
    if COLLECTOR
        .set(Mutex::new(Collector::new(io::stderr())))
        .is_err()
    {
        return None;
    }
    if log::set_logger(&LOGGER).is_err() {
        if let Some(mut collector) = COLLECTOR.get().and_then(|c| c.try_lock().ok()) {
            collector.finish("logger_already_installed");
        }
        return None;
    }
    log::set_max_level(log::LevelFilter::Warn);
    if let Some(mut collector) = COLLECTOR.get().and_then(|c| c.try_lock().ok()) {
        collector.record(Duration::ZERO, "enabled", |record| {
            let _ = write!(
                record,
                "max_events={MAX_EVENTS} max_bytes={MAX_BYTES} max_seconds=30"
            );
        });
        ENABLED.store(!collector.stopped, Ordering::Release);
    }
    Some(Guard)
}

impl Drop for Guard {
    fn drop(&mut self) {
        ENABLED.store(false, Ordering::Release);
        if let Some(mut collector) = COLLECTOR.get().and_then(|c| c.lock().ok()) {
            collector.finish("application_returned");
        }
    }
}

fn with_collector(f: impl FnOnce(&mut Collector<io::Stderr>, Duration)) {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }
    // Do not block or recurse through a logging formatter that logs again.
    if let Some(mut collector) = COLLECTOR.get().and_then(|c| c.try_lock().ok()) {
        let elapsed = collector.started.elapsed();
        f(&mut collector, elapsed);
        if collector.stopped {
            ENABLED.store(false, Ordering::Release);
        }
    }
}

/// Fetches the actual compositor information only after collection admission.
pub(crate) fn selected(information: impl FnOnce() -> compositor::Information) {
    with_collector(|collector, elapsed| {
        collector.record(elapsed, "compositor_selected", |record| {
            let info = information();
            let _ = write!(record, "adapter={} backend={}", info.adapter, info.backend);
        });
    });
}

/// Do not Debug-format the complete initialization error/settings tree.
pub(crate) fn initialization_failed() {
    with_collector(|collector, elapsed| {
        collector.record(elapsed, "compositor_initialization_failed", |_| {});
    });
}

// Sampling is process-wide, matching the original first-frame observer. Each
// geometry event carries its own window ID; the next redraw carries its actual
// window ID, so cross-window events must not be interpreted as a same-window pair.
// A frame-local token avoids reusing an earlier sample when try_lock skips a
// hook. Missing observations still cannot establish that a callback was absent.
#[derive(Clone, Copy)]
pub(crate) struct SampleToken {
    window: window::Id,
    sequence: u32,
}

#[derive(Default)]
struct FrameSamples {
    redraws: u32,
    geometry_pending: bool,
}
impl FrameSamples {
    fn geometry(&mut self) {
        self.geometry_pending = true;
    }

    fn redraw(&mut self, id: window::Id) -> Option<SampleToken> {
        self.redraws = self.redraws.saturating_add(1);
        let sample = self.redraws <= 2 || self.geometry_pending;
        self.geometry_pending = false;
        sample.then_some(SampleToken {
            window: id,
            sequence: self.redraws,
        })
    }
}

fn sample_sequence(token: Option<SampleToken>, id: window::Id) -> Option<u32> {
    token
        .filter(|token| token.window == id)
        .map(|token| token.sequence)
}

fn viewport_fields(record: &mut Record, viewport: &Viewport) {
    let logical = viewport.logical_size();
    let physical = viewport.physical_size();
    let _ = write!(
        record,
        "logical={}x{} physical={}x{} scale={}",
        logical.width,
        logical.height,
        physical.width,
        physical.height,
        viewport.scale_factor()
    );
}

pub(crate) fn geometry_changed(
    id: window::Id,
    kind: &'static str,
    viewport: &Viewport,
    raw_geometry: impl FnOnce() -> (u32, u32, f64),
) {
    with_collector(|collector, elapsed| {
        if !collector.admit(elapsed) {
            return;
        }
        collector.frames.geometry();
        collector.record(elapsed, "geometry_event", |record| {
            let (width, height, scale) = raw_geometry();
            let _ = write!(
                record,
                "window={id:?} event={kind} raw_physical={width}x{height} raw_scale={scale} "
            );
            viewport_fields(record, viewport);
        });
    });
}

pub(crate) fn redrawing(id: window::Id, viewport: &Viewport) -> Option<SampleToken> {
    let mut admitted = None;
    with_collector(|collector, elapsed| {
        if !collector.admit(elapsed) {
            return;
        }
        if let Some(token) = collector.frames.redraw(id) {
            collector.record(elapsed, "redraw", |record| {
                let _ = write!(record, "window={id:?} sequence={} ", token.sequence);
                viewport_fields(record, viewport);
            });
            if !collector.stopped {
                admitted = Some(token);
            }
        }
    });
    admitted
}

pub(crate) fn presenting(
    token: Option<SampleToken>,
    id: window::Id,
    viewport: &Viewport,
) -> Option<SampleToken> {
    let mut admitted = None;
    let sequence = sample_sequence(token, id)?;
    with_collector(|collector, elapsed| {
        collector.record(elapsed, "present_attempt", |record| {
            let _ = write!(record, "window={id:?} sequence={sequence} ");
            viewport_fields(record, viewport);
        });
        if !collector.stopped {
            admitted = token;
        }
    });
    admitted
}

pub(crate) fn presented(
    token: Option<SampleToken>,
    id: window::Id,
    error: Option<&compositor::SurfaceError>,
) {
    with_collector(|collector, elapsed| {
        if !collector.admit(elapsed) {
            return;
        }
        let sequence = sample_sequence(token, id);
        if error.is_none() && sequence.is_none() {
            return;
        }
        let status = match error {
            None => "ok",
            Some(compositor::SurfaceError::Timeout) => "timeout",
            Some(compositor::SurfaceError::Outdated) => "outdated",
            Some(compositor::SurfaceError::Lost) => "lost",
            Some(compositor::SurfaceError::OutOfMemory) => "out_of_memory",
            Some(compositor::SurfaceError::Other) => "other",
        };
        collector.record(elapsed, "present_result", |record| {
            let _ = write!(
                record,
                "window={id:?} sequence={sequence:?} status={status}"
            );
        });
    });
}

fn allowed(metadata: &log::Metadata<'_>) -> bool {
    metadata.level() <= log::Level::Warn
        && matches!(
            metadata.target(),
            "iced_winit" | "iced_wgpu::window::compositor" | "iced_renderer::fallback"
        )
}

struct GraphicsLogger;
impl log::Log for GraphicsLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        ENABLED.load(Ordering::Acquire) && allowed(metadata)
    }

    fn log(&self, record: &log::Record<'_>) {
        // Reject before touching format arguments, even if log() is called directly.
        if !self.enabled(record.metadata()) {
            return;
        }
        with_collector(|collector, elapsed| collector.log(elapsed, record));
    }

    fn flush(&self) {}
}

struct Collector<W> {
    writer: W,
    started: Instant,
    events: usize,
    bytes: usize,
    stopped: bool,
    frames: FrameSamples,
}

impl<W: io::Write> Collector<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            started: Instant::now(),
            events: 0,
            bytes: 0,
            stopped: false,
            frames: FrameSamples::default(),
        }
    }

    fn admit(&mut self, elapsed: Duration) -> bool {
        if self.stopped {
            return false;
        }
        let reason = if elapsed >= MAX_DURATION {
            Some("time_limit")
        } else if self.events >= MAX_EVENTS {
            Some("event_limit")
        } else if self.bytes + RECORD_BYTES + STOP_RESERVE > MAX_BYTES {
            Some("byte_limit")
        } else {
            None
        };
        if let Some(reason) = reason {
            self.finish(reason);
            false
        } else {
            true
        }
    }

    fn record(&mut self, elapsed: Duration, kind: &str, fields: impl FnOnce(&mut Record)) {
        if !self.admit(elapsed) {
            return;
        }
        let mut record = Record::new();
        let _ = write!(
            record,
            "centeral.graphics elapsed_ms={} kind={kind} ",
            elapsed.as_millis()
        );
        fields(&mut record);
        self.events += 1;
        self.write_record(&mut record);
    }

    fn log(&mut self, elapsed: Duration, event: &log::Record<'_>) {
        if !allowed(event.metadata()) {
            return;
        }
        self.record(elapsed, "graphics_log", |record| {
            let _ = write!(
                record,
                "target={} level={} message={}",
                event.target(),
                event.level(),
                event.args()
            );
        });
    }

    fn write_record(&mut self, record: &mut Record) {
        let bytes = record.complete();
        // Reservation is made before formatting; partial I/O failure disables collection.
        self.bytes += bytes.len();
        if self.writer.write_all(bytes).is_err() {
            self.stopped = true;
        }
    }

    fn finish(&mut self, reason: &str) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        let mut record = Record::new();
        let _ = write!(
            record,
            "centeral.graphics kind=stopped reason={reason} events={} bytes={}",
            self.events, self.bytes
        );
        self.write_record(&mut record);
    }
}

struct Record {
    bytes: [u8; RECORD_BYTES],
    len: usize,
    truncated: bool,
}
impl Record {
    fn new() -> Self {
        Self {
            bytes: [0; RECORD_BYTES],
            len: 0,
            truncated: false,
        }
    }
    fn complete(&mut self) -> &[u8] {
        if self.truncated {
            let suffix = b" [truncated]";
            self.bytes[self.len..self.len + suffix.len()].copy_from_slice(suffix);
            self.len += suffix.len();
        }
        self.bytes[self.len] = b'\n';
        self.len += 1;
        &self.bytes[..self.len]
    }
}
impl fmt::Write for Record {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for character in text.chars() {
            let character = if character.is_control() {
                '?'
            } else {
                character
            };
            let mut encoded = [0; 4];
            let bytes = character.encode_utf8(&mut encoded).as_bytes();
            if self.len + bytes.len() > RECORD_BYTES - 16 {
                self.truncated = true;
                return Err(fmt::Error);
            }
            self.bytes[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn samples_first_two_and_next_redraw_after_geometry_only() {
        let id = window::Id::unique();
        let mut samples = FrameSamples::default();
        for expected in [Some(1), Some(2), None, None] {
            assert_eq!(sample_sequence(samples.redraw(id), id), expected);
        }
        samples.geometry();
        samples.geometry(); // Multiple notifications before a redraw coalesce.
        assert_eq!(sample_sequence(samples.redraw(id), id), Some(5));
        assert_eq!(sample_sequence(samples.redraw(id), id), None);
    }

    #[test]
    fn missing_redraw_token_cannot_reuse_previous_frame_sequence() {
        let first = window::Id::unique();
        let other = window::Id::unique();
        let mut samples = FrameSamples::default();
        let previous = samples.redraw(first);
        assert_eq!(sample_sequence(previous, first), Some(1));
        assert_eq!(sample_sequence(previous, other), None);
        // A skipped try_lock returns None to this frame's local token. There is
        // no collector.current or collector.attempt from which to reuse frame1.
        let skipped_redraw = None;
        assert_eq!(sample_sequence(skipped_redraw, first), None);
        assert!(
            presenting(
                skipped_redraw,
                first,
                &Viewport::with_physical_size(crate::core::Size::new(10, 10), 1.0)
            )
            .is_none()
        );
        samples.redraws = u32::MAX;
        samples.geometry();
        assert_eq!(
            sample_sequence(samples.redraw(first), first),
            Some(u32::MAX)
        );
        assert_eq!(sample_sequence(samples.redraw(first), first), None);
    }

    struct Sensitive;
    impl fmt::Display for Sensitive {
        fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
            panic!("rejected content must never be formatted")
        }
    }

    #[test]
    fn disabled_logger_never_formats_even_an_allowed_target() {
        use log::Log as _;
        assert!(!ENABLED.load(Ordering::Acquire));
        LOGGER.log(
            &log::Record::builder()
                .target("iced_winit")
                .level(log::Level::Warn)
                .args(format_args!("{Sensitive}"))
                .build(),
        );
    }

    #[test]
    fn rejects_sensitive_targets_and_info_before_formatting() {
        let mut collector = Collector::new(Vec::new());
        for (target, level) in [
            ("centeral::service", log::Level::Error),
            ("iced_winit::clipboard", log::Level::Warn),
            ("iced_winit", log::Level::Info),
        ] {
            collector.log(
                Duration::ZERO,
                &log::Record::builder()
                    .target(target)
                    .level(level)
                    .args(format_args!("{Sensitive}"))
                    .build(),
            );
        }
        assert!(collector.writer.is_empty());
        assert_eq!(collector.events, 0);
    }

    #[test]
    fn records_only_admitted_graphics_fields_and_escapes_control_characters() {
        let mut collector = Collector::new(Vec::new());
        collector.log(
            Duration::ZERO,
            &log::Record::builder()
                .target("iced_winit")
                .level(log::Level::Warn)
                .args(format_args!("surface\nwarning\u{1b}"))
                .build(),
        );
        collector.finish("application_returned");
        let output = String::from_utf8(collector.writer).unwrap();
        assert!(output.contains("target=iced_winit level=WARN message=surface?warning?"));
        assert_eq!(output.lines().count(), 2);
        assert!(output.contains("kind=stopped reason=application_returned"));
    }

    #[test]
    fn elapsed_and_event_limits_stop_before_formatting() {
        for by_time in [true, false] {
            let mut collector = Collector::new(Vec::new());
            if !by_time {
                collector.events = MAX_EVENTS;
            }
            let called = Cell::new(false);
            collector.record(
                if by_time {
                    MAX_DURATION
                } else {
                    Duration::ZERO
                },
                "rejected",
                |_| called.set(true),
            );
            collector.record(Duration::ZERO, "rejected_again", |_| called.set(true));
            assert!(!called.get());
            let output = String::from_utf8(collector.writer).unwrap();
            assert_eq!(output.lines().count(), 1);
            assert!(output.contains(if by_time {
                "reason=time_limit"
            } else {
                "reason=event_limit"
            }));
        }
    }

    #[test]
    fn byte_limit_and_record_truncation_are_bounded() {
        let mut collector = Collector::new(Vec::new());
        let long = "界".repeat(RECORD_BYTES);
        for _ in 0..MAX_EVENTS {
            collector.record(Duration::ZERO, "bounded", |record| {
                let _ = write!(record, "{long}");
            });
        }
        assert!(collector.stopped);
        assert!(collector.writer.len() <= MAX_BYTES);
        let output = String::from_utf8(collector.writer).unwrap();
        assert!(output.contains("[truncated]"));
        assert!(output.contains("reason=byte_limit"));
        assert_eq!(output.matches("kind=stopped").count(), 1);
        assert!(output.lines().all(|line| line.len() < RECORD_BYTES));
    }

    #[test]
    fn broken_output_stops_without_panic_or_further_formatting() {
        struct Broken;
        impl io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut collector = Collector::new(Broken);
        collector.record(Duration::ZERO, "enabled", |_| {});
        assert!(collector.stopped);
        collector.record(Duration::ZERO, "ignored", |_| panic!("must not format"));
        collector.finish("application_returned");
    }
}
