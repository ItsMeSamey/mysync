//! Ephemeral authenticated connection observations, separate from saved device history.
use super::{Message, State, Tab, features};
use centeral_sdk::protocol::{ConnectionMetricRecord, ConnectionRoute};
use iced::Task;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SAMPLE_AGE: Duration = Duration::from_secs(6);
const MAX_RECORDS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    sequence: u64,
    epoch: u64,
    started: Instant,
    context: features::Context,
}

#[derive(Clone, Debug)]
pub struct Completion {
    request: Request,
    result: Result<Vec<ConnectionMetricRecord>, ()>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DevicePath {
    route: ConnectionRoute,
    selected_local: bool,
}

#[derive(Default)]
pub struct Model {
    context: Option<features::Context>,
    sequence: u64,
    epoch: u64,
    epoch_exhausted: bool,
    pending: Option<Request>,
    last_started: Option<Instant>,
    sampled_at: Option<Instant>,
    routes: BTreeMap<String, DevicePath>,
    unavailable: bool,
}

impl Model {
    fn bind(&mut self, context: Option<features::Context>) {
        if self.context != context {
            match self.epoch.checked_add(1) {
                Some(epoch) => self.epoch = epoch,
                None => self.epoch_exhausted = true,
            }
            self.context = context;
            self.last_started = None;
            self.clear_sample();
            self.unavailable = self.epoch_exhausted;
            // Keep the owned read until its completion (including timeout), so
            // Provider retirement cannot race an unaccounted task.
        }
    }

    fn clear_sample(&mut self) {
        self.sampled_at = None;
        self.routes.clear();
    }

    fn begin(&mut self, now: Instant) -> Option<Request> {
        if self.epoch_exhausted
            || self.pending.is_some()
            || self
                .last_started
                .is_some_and(|at| now.saturating_duration_since(at) < POLL_INTERVAL)
        {
            return None;
        }
        let context = self.context.clone()?;
        self.sequence = self.sequence.checked_add(1)?;
        let request = Request {
            sequence: self.sequence,
            epoch: self.epoch,
            started: now,
            context,
        };
        self.pending = Some(request.clone());
        self.last_started = Some(now);
        Some(request)
    }

    fn complete(&mut self, completion: Completion, _now: Instant) {
        if self.pending.as_ref() != Some(&completion.request) {
            return;
        }
        self.pending = None;
        if self.epoch_exhausted
            || self.context.as_ref() != Some(&completion.request.context)
            || self.epoch != completion.request.epoch
        {
            return;
        }
        self.clear_sample();
        match completion.result {
            Ok(records) if records.len() <= MAX_RECORDS => {
                for record in records {
                    if record.account_public_key != completion.request.context.account_id {
                        continue;
                    }
                    // Multiple live transports are not necessarily comparable by
                    // generation. A conflicting path is unknown, never guessed.
                    let path = DevicePath {
                        route: record.route,
                        selected_local: record.route == ConnectionRoute::Direct
                            && record.selected_local_candidate.is_some_and(|candidate| {
                                !candidate.endpoint.is_empty()
                                    && Some(candidate.endpoint.as_str())
                                        == record.remote_endpoint.as_deref()
                            }),
                    };
                    self.routes
                        .entry(record.device_id)
                        .and_modify(|current| {
                            if current.route != path.route {
                                current.route = ConnectionRoute::Unknown;
                            }
                            current.selected_local &= path.selected_local;
                        })
                        .or_insert(path);
                }
                self.sampled_at = Some(completion.request.started);
                self.unavailable = false;
            }
            _ => self.unavailable = true,
        }
    }

    pub fn is_quiescent(&self) -> bool {
        self.pending.is_none()
    }

    pub fn suspend(&mut self) {
        self.bind(None);
    }

    fn fresh(&self, now: Instant) -> bool {
        self.context.is_some()
            && self
                .sampled_at
                .is_some_and(|at| now.saturating_duration_since(at) <= MAX_SAMPLE_AGE)
    }

    fn route_at(&self, account: &str, device: &str, now: Instant) -> Option<DevicePath> {
        if !self.fresh(now) || self.context.as_ref()?.account_id != account {
            return None;
        }
        self.routes.get(device).copied()
    }

    pub fn label(&self, account: &str, device: &str) -> Option<&'static str> {
        let path = self.route_at(account, device, Instant::now())?;
        match path.route {
            ConnectionRoute::Direct if path.selected_local => {
                Some("Connected · Direct · local address")
            }
            ConnectionRoute::Direct => Some("Connected · Direct"),
            ConnectionRoute::Relayed => Some("Connected · Via relay"),
            ConnectionRoute::Unknown => Some("Connected · Path unknown"),
        }
    }

    pub fn hint(&self) -> Option<&'static str> {
        self.context.as_ref()?;
        if self.unavailable {
            Some("Connection status unavailable")
        } else if !self.fresh(Instant::now()) {
            Some(if self.pending.is_some() {
                "Checking connections…"
            } else {
                "Connection status unavailable"
            })
        } else {
            None
        }
    }
}

pub fn reconcile(state: &mut State) -> Task<Message> {
    let visible = super::snapshot_context_active(state)
        && state.tab == Tab::Overview
        && state.modal.is_none()
        && (super::device_inspection::wide(state)
            || state.device_inspection.as_ref().is_none_or(|binding| {
                super::device_inspection::active_binding(state) == Some(binding)
                    && super::device_details_current(state, binding)
            }))
        && !state.navigation_open
        && state.feature_retirement.is_none()
        && state.service_runtime.is_some();
    let context = visible
        .then(|| state.feature_context.clone())
        .flatten()
        .filter(|context| {
            context.account_id == state.public_key
                && context.generation == state.feature_generation
                && Some(context.endpoint.port) == state.ipc_port
        });
    state.device_connections.bind(context);
    let Some(request) = state.device_connections.begin(Instant::now()) else {
        return Task::none();
    };
    Task::perform(
        async move {
            let result = tokio::time::timeout(READ_TIMEOUT, async {
                let client = centeral_sdk::Client::connect_to_endpoint(
                    super::UI_APP_ID,
                    request.context.endpoint.clone(),
                )
                .await
                .map_err(|_| ())?;
                let (account, _) = client.identity().await.map_err(|_| ())?;
                if account != request.context.account_id {
                    return Err(());
                }
                client.connection_metrics().await.map_err(|_| ())
            })
            .await
            .unwrap_or(Err(()));
            Box::new(Completion { request, result })
        },
        Message::DeviceConnectionsFinished,
    )
}

pub fn finish(state: &mut State, completion: Completion) -> Task<Message> {
    // Reuse this existing authenticated observation; it adds no polling or I/O.
    // An older result cannot invalidate a subsequently checked comparison.
    if state.device_connections.pending.as_ref() == Some(&completion.request)
        && state.device_connections.context.as_ref() == Some(&completion.request.context)
        && state.device_connections.epoch == completion.request.epoch
        && Instant::now().saturating_duration_since(completion.request.started) <= MAX_SAMPLE_AGE
        && let Ok(records) = &completion.result
        && records.len() <= MAX_RECORDS
    {
        features::files::observe_completed_connections(
            &mut state.files,
            &completion.request.context,
            records,
            completion.request.started,
        );
        features::managed::observe_completed_connections(
            &mut state.managed_folders.runtime,
            &completion.request.context,
            records,
            completion.request.started,
        );
    }
    state
        .device_connections
        .complete(completion, Instant::now());
    Task::none()
}

#[cfg(test)]
pub fn render_fixture(account: &str, result: Option<Result<ConnectionMetricRecord, ()>>) -> Model {
    let mut model = Model::default();
    let now = Instant::now();
    model.bind(Some(tests::context(account, 1, "render-only")));
    let request = model.begin(now).unwrap();
    if let Some(result) = result {
        model.complete(
            Completion {
                request,
                result: result.map(|metric| vec![metric]),
            },
            now,
        );
    }
    model
}

#[cfg(test)]
pub(super) fn sample_fixture(
    account: &str,
    age_seconds: u64,
    result: Result<Vec<ConnectionMetricRecord>, ()>,
) -> Model {
    let mut model = Model::default();
    let now = Instant::now();
    model.bind(Some(tests::context(account, 1, "render-only")));
    let request = model.begin(now - Duration::from_secs(age_seconds)).unwrap();
    model.complete(Completion { request, result }, now);
    model
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(super) fn context(account: &str, generation: u64, token: &str) -> features::Context {
        features::Context {
            account_id: account.into(),
            generation,
            endpoint: centeral_sdk::Endpoint {
                port: 3210,
                token: token.into(),
            },
            config_dir: "test-devices".into(),
        }
    }
    pub(in crate::app) fn metric(
        account: &str,
        device: &str,
        route: ConnectionRoute,
    ) -> ConnectionMetricRecord {
        ConnectionMetricRecord {
            account_public_key: account.into(),
            device_id: device.into(),
            generation: 9,
            route,
            remote_endpoint: None,
            selected_local_candidate: None,
            transport_socket: None,
            sent_frame_bytes: 0,
            received_frame_bytes: 0,
            sent_frames: 0,
            received_frames: 0,
            connected_elapsed_ms: 1,
        }
    }
    #[test]
    fn exact_account_device_and_ambiguous_route_are_projected_without_offline_inference() {
        let now = Instant::now();
        let mut model = Model::default();
        model.bind(Some(context("a", 1, "one")));
        let request = model.begin(now).unwrap();
        model.complete(
            Completion {
                request,
                result: Ok(vec![
                    metric("b", "other", ConnectionRoute::Direct),
                    metric("a", "exact opaque/device", ConnectionRoute::Direct),
                    metric("a", "ambiguous", ConnectionRoute::Direct),
                    metric("a", "ambiguous", ConnectionRoute::Relayed),
                ]),
            },
            now,
        );
        assert_eq!(
            model
                .route_at("a", "exact opaque/device", now)
                .map(|path| path.route),
            Some(ConnectionRoute::Direct)
        );
        assert_eq!(
            model.route_at("a", "ambiguous", now).map(|path| path.route),
            Some(ConnectionRoute::Unknown)
        );
        assert_eq!(model.route_at("a", "other", now), None);
        assert_eq!(model.route_at("b", "exact opaque/device", now), None);
        assert_eq!(model.route_at("a", "missing", now), None);
        assert_eq!(
            model.route_at(
                "a",
                "exact opaque/device",
                now + MAX_SAMPLE_AGE + Duration::from_millis(1)
            ),
            None
        );
    }
    pub(in crate::app) fn selected_metric(
        account: &str,
        device: &str,
        route: ConnectionRoute,
    ) -> ConnectionMetricRecord {
        let endpoint = "192.0.2.3:4242";
        let mut record = metric(account, device, route);
        record.remote_endpoint = Some(endpoint.into());
        record.selected_local_candidate = Some(centeral_sdk::protocol::SelectedLocalCandidate {
            endpoint: endpoint.into(),
            local_address: "192.0.2.2".into(),
            netmask: "255.255.255.0".into(),
            prefix_len: 24,
            interface_index: None,
            revision: 1,
        });
        record
    }

    #[test]
    fn local_address_requires_matching_selected_endpoint_across_all_direct_records() {
        let selected = |device, route| selected_metric("a", device, route);
        let direct = ConnectionRoute::Direct;
        let relay = ConnectionRoute::Relayed;
        let mut mismatch = selected("mismatch", direct);
        mismatch.remote_endpoint = Some("192.0.2.4:4242".into());
        let now = Instant::now();
        let mut model = Model::default();
        model.bind(Some(context("a", 1, "one")));
        let request = model.begin(now).unwrap();
        model.complete(
            Completion {
                request,
                result: Ok(vec![
                    selected("local", direct),
                    selected("local", direct),
                    selected("mixed", direct),
                    metric("a", "mixed", direct),
                    selected("mixed", direct),
                    mismatch,
                    selected("relay", relay),
                    selected("conflict", direct),
                    selected("conflict", relay),
                    selected("conflict", direct),
                ]),
            },
            now,
        );
        assert_eq!(
            model.label("a", "local"),
            Some("Connected · Direct · local address")
        );
        assert_eq!(model.label("a", "mixed"), Some("Connected · Direct"));
        assert_eq!(model.label("a", "mismatch"), Some("Connected · Direct"));
        assert_eq!(model.label("a", "relay"), Some("Connected · Via relay"));
        assert_eq!(
            model.label("a", "conflict"),
            Some("Connected · Path unknown")
        );
        assert_eq!(
            model.route_at("a", "local", now + MAX_SAMPLE_AGE + POLL_INTERVAL),
            None
        );
    }

    #[test]
    fn provider_turnover_and_old_completion_cannot_publish_or_release_new_request() {
        let now = Instant::now();
        let mut model = Model::default();
        model.bind(Some(context("a", 1, "one")));
        let old = model.begin(now).unwrap();
        model.bind(Some(context("a", 2, "two")));
        assert!(!model.is_quiescent());
        assert!(model.begin(now).is_none());
        let old_done = Completion {
            request: old,
            result: Ok(vec![metric("a", "d", ConnectionRoute::Direct)]),
        };
        model.complete(old_done.clone(), now);
        assert!(model.is_quiescent());
        assert_eq!(model.route_at("a", "d", now), None);
        let new = model.begin(now).unwrap();
        model.complete(old_done, now);
        assert!(!model.is_quiescent());
        model.complete(
            Completion {
                request: new,
                result: Ok(vec![metric("a", "d", ConnectionRoute::Relayed)]),
            },
            now,
        );
        assert_eq!(
            model.route_at("a", "d", now).map(|path| path.route),
            Some(ConnectionRoute::Relayed)
        );
    }
    #[test]
    fn exhausted_epoch_drains_owned_read_without_republishing_or_reusing_identity() {
        let now = Instant::now();
        let owner = context("a", 1, "one");
        let mut model = Model {
            epoch: u64::MAX - 1,
            ..Model::default()
        };
        model.bind(Some(owner.clone()));
        let request = model.begin(now).unwrap();
        model.suspend();
        model.bind(Some(owner));
        assert!(model.epoch_exhausted);
        assert!(!model.is_quiescent());
        assert!(model.begin(now).is_none());
        model.complete(
            Completion {
                request,
                result: Ok(vec![metric("a", "d", ConnectionRoute::Direct)]),
            },
            now,
        );
        assert!(model.is_quiescent());
        assert_eq!(model.route_at("a", "d", now), None);
        assert!(model.begin(now + POLL_INTERVAL).is_none());
        assert_eq!(model.hint(), Some("Connection status unavailable"));
    }

    #[test]
    fn leaving_and_returning_to_same_provider_rejects_previous_visibility_epoch() {
        let now = Instant::now();
        let mut model = Model::default();
        let owner = context("a", 1, "one");
        model.bind(Some(owner.clone()));
        let request = model.begin(now).unwrap();
        model.suspend();
        model.bind(Some(owner));
        model.complete(
            Completion {
                request,
                result: Ok(vec![metric("a", "d", ConnectionRoute::Direct)]),
            },
            now,
        );
        assert!(model.is_quiescent());
        assert_eq!(model.route_at("a", "d", now), None);
        assert!(model.begin(now).is_some());
    }
    #[test]
    fn error_hidden_and_empty_refresh_clear_positive_status_and_owned_read_drains() {
        let now = Instant::now();
        let mut model = Model::default();
        model.bind(Some(context("a", 1, "one")));
        let request = model.begin(now).unwrap();
        model.complete(
            Completion {
                request,
                result: Ok(vec![metric("a", "d", ConnectionRoute::Direct)]),
            },
            now,
        );
        let request = model.begin(now + POLL_INTERVAL).unwrap();
        model.complete(
            Completion {
                request,
                result: Err(()),
            },
            now + POLL_INTERVAL,
        );
        assert_eq!(model.route_at("a", "d", now + POLL_INTERVAL), None);
        assert!(model.unavailable);
        let request = model.begin(now + POLL_INTERVAL * 2).unwrap();
        model.suspend();
        assert!(!model.is_quiescent());
        model.complete(
            Completion {
                request,
                result: Ok(vec![metric("a", "d", ConnectionRoute::Direct)]),
            },
            now,
        );
        assert!(model.is_quiescent());
        assert_eq!(model.route_at("a", "d", now), None);
        model.bind(Some(context("a", 1, "one")));
        let request = model.begin(now).unwrap();
        model.complete(
            Completion {
                request,
                result: Ok(vec![]),
            },
            now,
        );
        assert!(model.fresh(now));
        assert!(!model.unavailable);
        assert_eq!(model.route_at("a", "d", now), None);
    }
}
