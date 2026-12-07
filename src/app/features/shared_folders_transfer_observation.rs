//! Test-only collection of the production upload worker's existing safe metric.
//! Included only by the cfg(test) Controller fixture, never the application.
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex};
use tracing::{
    Event, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};

const TARGET: &str = "centeral::shared_folders_fixture::shared_folders_upload";
const CODE: &str = "shared_folder_upload_transfer_measurement";
const METRIC: &str = "local_begin_request_start_to_matching_committed_receipt";
const MAX_SAMPLES: usize = 8;
const MAX_SAMPLE_BYTES: usize = 2048;

type ChunkKey = (String, u64, u64, u64, u64);

#[derive(Default)]
struct Collected {
    samples: Vec<Value>,
    rejected_samples: u64,
    overflowed: bool,
    chunks: BTreeMap<ChunkKey, ChunkTimes>,
    attribution_rejected: u64,
    attribution_overflow: bool,
}

pub(super) struct Collector(Arc<Mutex<Collected>>);
impl Collector {
    /// The caller selects one ignored test in a disposable process. A global
    /// subscriber reaches the worker's tokio::spawn; a thread-local one does not.
    /// Refuse an existing subscriber before creating any fixture resources.
    pub(super) fn install() -> Result<Self, &'static str> {
        Self::install_mode(false)
    }

    pub(super) fn install_attribution() -> Result<Self, &'static str> {
        Self::install_mode(true)
    }

    fn install_mode(attribution: bool) -> Result<Self, &'static str> {
        let collected = Arc::new(Mutex::new(Collected::default()));
        tracing::subscriber::set_global_default(MetricSubscriber(collected.clone(), attribution))
            .map_err(|_| "test transfer metric subscriber already installed")?;
        Ok(Self(collected))
    }

    /// Called after the original cleanup/join attempt, including on failure.
    /// This observation never changes operation receipts or test pass criteria.
    pub(super) fn snapshot(&self) -> Value {
        match self.0.lock() {
            Ok(collected) => json!({
                "source": "existing_production_transfer_metric",
                "maximum_samples": MAX_SAMPLES,
                "maximum_sample_bytes": MAX_SAMPLE_BYTES,
                "samples": collected.samples,
                "rejected_samples": collected.rejected_samples,
                "overflowed": collected.overflowed,
                "collector_lock_poisoned": false,
                "semantics": "Worker completion event order; no invented elapsed time or session identity. Cleanup and Controller workflow clocks remain separate."
            }),
            Err(_) => json!({
                "source": "existing_production_transfer_metric",
                "samples": [],
                "collector_lock_poisoned": true
            }),
        }
    }
}

struct MetricSubscriber(Arc<Mutex<Collected>>, bool);
impl Subscriber for MetricSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        // enabled! is a metadata hint without the event's fields. The isolated
        // mode admits this exact target; event() still validates every field.
        if metadata.target() == "centeral::upload_attribution" {
            return self.1 && *metadata.level() == tracing::Level::INFO;
        }
        metadata.is_event()
            && metadata.target() == TARGET
            && *metadata.level() == tracing::Level::INFO
            && metadata.fields().field("code").is_some()
            && metadata.fields().field("sample").is_some()
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        if !self.enabled(event.metadata()) {
            return;
        }
        let mut fields = MetricFields::default();
        event.record(&mut fields);
        if self.1 && event.metadata().target() == "centeral::upload_attribution" {
            if !fields.attribution_code {
                return;
            }
            if let Ok(mut collected) = self.0.lock()
                && (fields.sample.overflowed || !collect_chunk(&mut collected, &fields.sample.text))
            {
                collected.attribution_rejected = collected.attribution_rejected.saturating_add(1);
            }
            return;
        }
        if !fields.matching_code {
            return;
        }
        let sample = if fields.sample.overflowed {
            None
        } else {
            safe_sample(&fields.sample.text)
        };
        if let Ok(mut collected) = self.0.lock() {
            if let Some(sample) = sample {
                if collected.samples.len() < MAX_SAMPLES {
                    collected.samples.push(sample);
                } else {
                    collected.overflowed = true;
                }
            } else {
                collected.rejected_samples = collected.rejected_samples.saturating_add(1);
            }
        }
    }
}

#[derive(Default)]
struct LimitedText {
    text: String,
    overflowed: bool,
}
impl fmt::Write for LimitedText {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if self.overflowed || value.len() > MAX_SAMPLE_BYTES.saturating_sub(self.text.len()) {
            self.overflowed = true;
            return Err(fmt::Error);
        }
        self.text.push_str(value);
        Ok(())
    }
}

#[derive(Default)]
struct MetricFields {
    matching_code: bool,
    attribution_code: bool,
    sample: LimitedText,
}
impl Visit for MetricFields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "code" => {
                self.matching_code = value == CODE;
                self.attribution_code = value == "upload_chunk_attribution";
            }
            "sample" => {
                let _ = self.sample.write_str(value);
            }
            _ => {}
        }
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        // Production records sample = %sample; tracing visits DisplayValue
        // through record_debug. Ignore message and every unrelated field.
        if field.name() == "sample" {
            let _ = write!(&mut self.sample, "{value:?}");
        }
    }
}

fn safe_sample(text: &str) -> Option<Value> {
    if text.len() > MAX_SAMPLE_BYTES {
        return None;
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let row = value.as_object()?;
    const KEYS: [&str; 13] = [
        "schema",
        "metric",
        "profile",
        "chunk_bytes",
        "expected_bytes",
        "acknowledged_bytes",
        "acknowledged_chunks",
        "complete",
        "integrity_verified",
        "elapsed_ns",
        "attempt_elapsed_ns",
        "begin_request_started",
        "cleanup_included",
    ];
    if row.len() != KEYS.len()
        || KEYS.iter().any(|key| !row.contains_key(*key))
        || value["schema"].as_u64() != Some(1)
        || value["metric"].as_str() != Some(METRIC)
        || !matches!(value["profile"].as_str(), Some("legacy_v1" | "stream_v2"))
        || value["chunk_bytes"].as_u64().is_none_or(|bytes| bytes == 0)
        || value["acknowledged_chunks"].as_u64().is_none()
        || value["cleanup_included"].as_bool() != Some(false)
    {
        return None;
    }
    let expected = value["expected_bytes"].as_u64()?;
    let acknowledged = value["acknowledged_bytes"].as_u64()?;
    let complete = value["complete"].as_bool()?;
    let begin = value["begin_request_started"].as_bool()?;
    if acknowledged > expected || value["integrity_verified"].as_bool() != Some(complete) {
        return None;
    }
    let attempt = if begin {
        Some(value["attempt_elapsed_ns"].as_u64()?)
    } else if value["attempt_elapsed_ns"].is_null() {
        None
    } else {
        return None;
    };
    if complete {
        let elapsed = value["elapsed_ns"].as_u64()?;
        if !begin || acknowledged != expected || attempt.is_none_or(|attempt| elapsed > attempt) {
            return None;
        }
    } else if !value["elapsed_ns"].is_null() {
        return None;
    }
    Some(value)
}

// One serial operation has 257 chunks. The larger finite bound retains partial
// observations without accepting unbounded unrelated event traffic.
const MAX_CHUNKS: usize = 1024;
#[derive(Default)]
struct LayerTime {
    started: bool,
    finished: bool,
    elapsed_ns: Option<u64>,
    ok: Option<bool>,
}
#[derive(Default)]
struct ChunkTimes {
    sdk: LayerTime,
    process: LayerTime,
    store: LayerTime,
}
fn collect_chunk(collected: &mut Collected, text: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let Some(row) = value.as_object() else {
        return false;
    };
    const KEYS: [&str; 9] = [
        "session",
        "operation",
        "request",
        "offset",
        "bytes",
        "layer",
        "edge",
        "elapsed_ns",
        "ok",
    ];
    if row.len() != KEYS.len() || KEYS.iter().any(|key| !row.contains_key(*key)) {
        return false;
    }
    let Some(session) = value["session"].as_str() else {
        return false;
    };
    if session.len() != 64 || !session.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let (Some(operation), Some(request), Some(offset), Some(bytes)) = (
        value["operation"].as_u64(),
        value["request"].as_u64(),
        value["offset"].as_u64(),
        value["bytes"].as_u64(),
    ) else {
        return false;
    };
    if operation == 0
        || request <= operation
        || bytes == 0
        || bytes > 65503
        || offset.checked_add(bytes).is_none()
    {
        return false;
    }
    let layer = value["layer"].as_str();
    if !matches!(layer, Some("sdk" | "process" | "store")) {
        return false;
    }
    let finish = match value["edge"].as_str() {
        Some("start") => false,
        Some("finish") => true,
        _ => return false,
    };
    if (!finish && (!value["elapsed_ns"].is_null() || !value["ok"].is_null()))
        || (finish
            && (value["ok"].as_bool().is_none()
                || (!value["elapsed_ns"].is_null() && value["elapsed_ns"].as_u64().is_none())))
    {
        return false;
    }
    let key = (session.to_owned(), operation, request, offset, bytes);
    if !collected.chunks.contains_key(&key) && collected.chunks.len() == MAX_CHUNKS {
        collected.attribution_overflow = true;
        return false;
    }
    let times = collected.chunks.entry(key).or_default();
    let time = match layer {
        Some("sdk") => &mut times.sdk,
        Some("process") => &mut times.process,
        _ => &mut times.store,
    };
    if finish {
        if time.finished || !time.started {
            return false;
        }
        time.finished = true;
        time.elapsed_ns = value["elapsed_ns"].as_u64();
        time.ok = value["ok"].as_bool();
    } else {
        if time.started {
            return false;
        }
        time.started = true;
    }
    true
}
fn layer_report(time: &LayerTime) -> Value {
    json!({"started":time.started,"finished":time.finished,"elapsed_ns":time.elapsed_ns,"ok":time.ok})
}
impl Collector {
    pub(super) fn attribution(&self, expected: Option<(&str, u64)>, integrity: bool) -> Value {
        let Ok(collected) = self.0.lock() else {
            return json!({"valid":false,"collector_lock_poisoned":true});
        };
        let expected = expected.map(|(session, operation)| {
            (
                hex::encode(<sha2::Sha256 as sha2::Digest>::digest(session.as_bytes())),
                operation,
            )
        });
        let mut rows = Vec::new();
        let mut sums = [Some(0u64); 3];
        let mut matched = 0u64;
        let mut next_offset = 0u64;
        let mut previous_request: Option<u64> = None;
        let mut sequence_valid = true;
        for ((session, operation, request, offset, bytes), times) in &collected.chunks {
            let bound = expected
                .as_ref()
                .is_some_and(|(s, op)| s == session && op == operation);
            let durations = match (&times.sdk, &times.process, &times.store) {
                (sdk, process, store)
                    if [sdk, process, store]
                        .iter()
                        .all(|t| t.started && t.finished && t.ok == Some(true)) =>
                {
                    sdk.elapsed_ns
                        .zip(process.elapsed_ns)
                        .zip(store.elapsed_ns)
                        .map(|((a, b), c)| [a, b, c])
                }
                _ => None,
            };
            let nested = durations.is_some_and(|d| d[0] >= d[1] && d[1] >= d[2]);
            if !bound
                || *offset != next_offset
                || *bytes != 16777217u64.saturating_sub(*offset).min(65503)
                || previous_request.unwrap_or(*operation).checked_add(1) != Some(*request)
            {
                sequence_valid = false;
            }
            next_offset = offset.saturating_add(*bytes);
            previous_request = Some(*request);
            if bound && nested {
                if let Some(d) = durations {
                    for (sum, value) in sums.iter_mut().zip(d) {
                        *sum = sum.and_then(|current| current.checked_add(value));
                    }
                }
                matched += 1;
            }
            rows.push(json!({"session_sha256":session,"operation":operation,"request":request,
                "offset":offset,"bytes":bytes,"bound_to_verified_receipt":bound,
                "sdk":layer_report(&times.sdk),"process":layer_report(&times.process),"store":layer_report(&times.store),
                "nested_durations_valid":nested,
                "other_host_ns":durations.and_then(|d| d[1].checked_sub(d[2])),
                "remaining_control_transport_ns":durations.and_then(|d| d[0].checked_sub(d[1]))}));
        }
        let aggregate_overflow = sums.iter().any(Option::is_none);
        let valid = integrity
            && sequence_valid
            && !aggregate_overflow
            && matched == 257
            && rows.len() == 257
            && next_offset == 16777217
            && collected.attribution_rejected == 0
            && !collected.attribution_overflow;
        json!({"valid":valid,"integrity_verified":integrity,"expected_receipt_bound":expected.is_some(),
            "validity_scope":"matched chunk measurement only; overall case and cleanup are separate",
            "cleanup_included":false,
            "unit":"nanoseconds; local monotonic durations, no cross-device timestamps",
            "maximum_rows":MAX_CHUNKS,"rows":rows,"matched_chunks":matched,
            "rejected_events":collected.attribution_rejected,"overflowed":collected.attribution_overflow,
            "sequence_valid":sequence_valid,"observed_end_offset":next_offset,
            "matched_sdk_ns":sums[0],"matched_process_ns":sums[1],"matched_store_ns":sums[2],
            "aggregate_overflow":aggregate_overflow,
            "matched_other_host_ns":sums[1].zip(sums[2]).and_then(|(process, store)| process.checked_sub(store)),
            "matched_remaining_control_transport_ns":sums[0].zip(sums[1]).and_then(|(sdk, process)| sdk.checked_sub(process)),
            "semantics":"Store is nested in process; process precedes host reply send. SDK includes validation, IPC, serialization, scheduling, queues, transport and reply. Residual is not RTT. Instrumentation overhead is present; partial sums are not successful-transfer attribution."})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Value {
        json!({"schema":1,"metric":METRIC,"profile":"stream_v2","chunk_bytes":65503,
            "expected_bytes":16777217,"acknowledged_bytes":16777217,"acknowledged_chunks":257,
            "complete":true,"integrity_verified":true,"elapsed_ns":10,"attempt_elapsed_ns":11,
            "begin_request_started":true,"cleanup_included":false})
    }
    #[test]
    fn safe_schema_preserves_complete_and_incomplete_timing_without_private_fields() {
        let value = sample();
        assert_eq!(safe_sample(&value.to_string()), Some(value.clone()));
        let mut incomplete = value.clone();
        incomplete["complete"] = json!(false);
        incomplete["integrity_verified"] = json!(false);
        incomplete["acknowledged_bytes"] = json!(65503);
        incomplete["acknowledged_chunks"] = json!(1);
        incomplete["elapsed_ns"] = Value::Null;
        assert_eq!(
            safe_sample(&incomplete.to_string()),
            Some(incomplete.clone())
        );
        incomplete["elapsed_ns"] = json!(10);
        assert!(safe_sample(&incomplete.to_string()).is_none());
        let mut extra = value;
        extra["path"] = json!("must not be collected");
        assert!(safe_sample(&extra.to_string()).is_none());
    }
    #[test]
    fn sample_formatting_is_bounded() {
        let mut output = LimitedText::default();
        assert!(output.write_str(&"x".repeat(MAX_SAMPLE_BYTES)).is_ok());
        assert!(output.write_str("y").is_err());
        assert!(output.overflowed);
        assert_eq!(output.text.len(), MAX_SAMPLE_BYTES);
    }
    #[test]
    fn subscriber_retains_only_matching_safe_events_and_reports_overflow() {
        let collected = Arc::new(Mutex::new(Collected::default()));
        let subscriber = MetricSubscriber(collected.clone(), false);
        tracing::subscriber::with_default(subscriber, || {
            let sample = sample();
            tracing::info!(target: "not.the.fixture", code = CODE, sample = %sample);
            tracing::info!(target: TARGET, code = "other", sample = %sample);
            for _ in 0..MAX_SAMPLES + 1 {
                tracing::info!(target: TARGET, code = CODE, sample = %sample);
            }
            tracing::info!(target: TARGET, code = CODE, sample = "invalid JSON");
        });
        let collected = collected.lock().expect("test collector lock");
        assert_eq!(collected.samples.len(), MAX_SAMPLES);
        assert!(collected.overflowed);
        assert_eq!(collected.rejected_samples, 1);
        drop(collected);

        let chunks = Arc::new(Mutex::new(Collected::default()));
        let subscriber = MetricSubscriber(chunks.clone(), true);
        let session = "owned-test-session";
        let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(session.as_bytes()));
        tracing::subscriber::with_default(subscriber, || {
            assert!(
                tracing::enabled!(target: "centeral::upload_attribution", tracing::Level::INFO)
            );
            for (layer, elapsed) in [("sdk", 30), ("process", 20), ("store", 10)] {
                let mut row = json!({"session":digest,"operation":3,"request":4,"offset":0,"bytes":65503,
                    "layer":layer,"edge":"start","elapsed_ns":null,"ok":null});
                tracing::info!(target: "centeral::upload_attribution", code = "upload_chunk_attribution", sample = %row);
                row["edge"] = json!("finish");
                row["elapsed_ns"] = json!(elapsed);
                row["ok"] = json!(true);
                tracing::info!(target: "centeral::upload_attribution", code = "upload_chunk_attribution", sample = %row);
            }
        });
        let collector = Collector(chunks.clone());
        let partial = collector.attribution(Some((session, 3)), true);
        assert_eq!(partial["valid"], false);
        assert_eq!(partial["matched_chunks"], 1);
        assert_eq!(partial["matched_other_host_ns"], 10);
        assert_eq!(partial["matched_remaining_control_transport_ns"], 10);
        assert_eq!(
            collector.attribution(Some(("other-session", 3)), true)["matched_chunks"],
            0
        );
        {
            let mut data = chunks.lock().expect("test chunk collector");
            let row = data
                .chunks
                .values_mut()
                .next()
                .expect("original matched row");
            row.store.elapsed_ns = Some(21);
        }
        let invalid = collector.attribution(Some((session, 3)), true);
        assert_eq!(invalid["rows"][0]["nested_durations_valid"], false);
        assert!(invalid["rows"][0]["other_host_ns"].is_null());
        assert_eq!(invalid["matched_chunks"], 0);
        {
            let mut data = chunks.lock().expect("test chunk collector");
            let row = data
                .chunks
                .values_mut()
                .next()
                .expect("original matched row");
            row.process.finished = false;
            row.process.ok = None;
            row.process.elapsed_ns = None;
        }
        let missing = collector.attribution(Some((session, 3)), false);
        assert_eq!(missing["rows"][0]["process"]["finished"], false);
        assert!(missing["rows"][0]["remaining_control_transport_ns"].is_null());
        assert_eq!(missing["valid"], false);

        let complete = Arc::new(Mutex::new(Collected::default()));
        tracing::subscriber::with_default(MetricSubscriber(complete.clone(), true), || {
            for chunk in 0..257u64 {
                let offset = chunk * 65503;
                for (layer, elapsed) in [("sdk", 30), ("process", 20), ("store", 10)] {
                    let mut row = json!({"session":digest,"operation":3,"request":4+chunk,"offset":offset,
                        "bytes":(16777217-offset).min(65503),"layer":layer,"edge":"start","elapsed_ns":null,"ok":null});
                    tracing::info!(target: "centeral::upload_attribution", code = "upload_chunk_attribution", sample = %row);
                    row["edge"] = json!("finish");
                    row["elapsed_ns"] = json!(elapsed);
                    row["ok"] = json!(true);
                    tracing::info!(target: "centeral::upload_attribution", code = "upload_chunk_attribution", sample = %row);
                }
            }
        });
        let collector = Collector(complete.clone());
        let report = collector.attribution(Some((session, 3)), true);
        assert_eq!(report["valid"], true);
        assert_eq!(report["matched_chunks"], 257);
        assert_eq!(report["matched_sdk_ns"], 257 * 30);
        assert_eq!(report["observed_end_offset"], 16777217);
        assert_eq!(report["aggregate_overflow"], false);
        assert_eq!(
            collector.attribution(Some((session, 3)), false)["valid"],
            false
        );
        tracing::subscriber::with_default(MetricSubscriber(complete.clone(), true), || {
            let duplicate = json!({"session":digest,"operation":3,"request":4,"offset":0,"bytes":65503,
                "layer":"sdk","edge":"finish","elapsed_ns":30,"ok":true});
            tracing::info!(target: "centeral::upload_attribution", code = "upload_chunk_attribution", sample = %duplicate);
        });
        let duplicate = collector.attribution(Some((session, 3)), true);
        assert_eq!(duplicate["valid"], false);
        assert_eq!(duplicate["rejected_events"], 1);
        {
            let mut data = complete.lock().expect("test complete collector");
            data.attribution_rejected = 0;
            for row in data.chunks.values_mut() {
                row.sdk.elapsed_ns = Some(u64::MAX);
                row.process.elapsed_ns = Some(u64::MAX - 1);
                row.store.elapsed_ns = Some(u64::MAX - 2);
            }
        }
        let overflow = collector.attribution(Some((session, 3)), true);
        assert_eq!(overflow["valid"], false);
        assert_eq!(overflow["aggregate_overflow"], true);
        assert_eq!(overflow["matched_chunks"], 257);
        assert!(
            overflow["matched_sdk_ns"].is_null()
                && overflow["matched_process_ns"].is_null()
                && overflow["matched_store_ns"].is_null()
                && overflow["matched_other_host_ns"].is_null()
                && overflow["matched_remaining_control_transport_ns"].is_null()
        );
        crate::service::upload_handler_observation::verify_correlation_cases();
    }
}
