//! SDK for local applications using Centeral as their single P2P control plane.

#![forbid(unsafe_code)]

pub mod app_unregister;
mod client;
mod compact_session_write;
pub mod conditional_kv;
#[cfg(feature = "endpoint-dns")]
pub mod device_dns;
pub mod device_names;
mod error;
pub mod file_transfer;
pub mod file_transfer_storage;
pub mod forward_lease;
pub use compact_session_write::compact_session_write_eligible;
mod compact_wait;
pub mod folder_run;
mod framing;
pub mod host_control;
pub mod live_folder;
pub mod read_wake;
pub mod live_folder_catalog;
pub mod live_folder_policy;
pub mod live_folder_request;
pub mod live_folder_upload;
pub mod android_upload_only;
pub mod local_integration;
pub mod managed_sync;
pub mod native_folder_session;
pub mod protocol;
pub mod publication_lease;
pub mod resource_exchange;
pub use mysync_operation_codec as owned_body;
pub mod owned_body_local;
pub mod owned_body_reply;
pub mod resource_deadline;
pub mod mail_owner_exchange;
pub mod subnet;
pub mod sync_point;
pub mod terminal_stream;
pub mod underlay;
pub mod vpn;
pub mod vpn_packet_lane;
pub use forward_lease::OwnedLocalForward;
pub use publication_lease::OwnedTunnelPublication;
mod server;
mod owned_resource_unix;
pub mod control_portable_exchange;
pub mod control_file_exchange;
#[cfg(all(target_os="linux",feature="owned-resource-unix"))]
pub use owned_resource_unix::{OwnedResourceConnection,RetainedResourceRole,socket_path as owned_resource_socket_path};

pub use client::Client;
pub use error::{Error, Result};
pub use protocol::ValueRange;
pub use server::{EndpointReservation, EndpointRetention, Handler, Server};

/// Keep the ordinary Android JSON boundary on the SDK's existing concrete
/// Request deserializer instead of compiling another copy in each JNI crate.
/// Caller-specific size limits, error projection and owner checks remain with
/// the caller. This is not a second wire parser or a new transport.
#[doc(hidden)]
#[inline(never)]
pub fn decode_request_json(raw: &str) -> serde_json::Result<protocol::Request> {
    serde_json::from_str(raw)
}


/// Opt-in compact event reply for a platform bridge that already owns the typed response.
#[doc(hidden)]
pub fn compact_event_reply(response: &protocol::Response) -> impl Serialize + '_ {
    compact_wait::WireResponse {
        response,
        compact: true,
    }
}

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Endpoint")
            .field("port", &self.port)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[cfg(unix)]
fn unix_endpoint_path(
    runtime_dir: Option<std::ffi::OsString>,
    config_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    // XDG directory values must be absolute; empty or relative values are unset.
    let base = [runtime_dir, config_home]
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .find(|path| path.is_absolute())
        .or_else(|| home.map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("centeral").join("endpoint.json"))
}

pub fn default_endpoint_path() -> PathBuf {
    #[cfg(unix)]
    if let Some(path) = unix_endpoint_path(
        std::env::var_os("XDG_RUNTIME_DIR"),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    ) {
        return path;
    }
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(path).join("centeral").join("endpoint.json");
    }
    std::env::temp_dir().join("centeral").join("endpoint.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{AppRecord, AppRegistration, Request, Response};

    #[test]
    fn request_json_boundary_matches_existing_serde_parser() {
        let mut inputs = [
            r#"{"operation":"ping"}"#,
            r#"{"\u006fperation":"ping"}"#,
            r#"{"operation":"ping","\u006fperation":"ping"}"#,
            r#"{"operation":"register_app","display_name":"café 雪 😀 e\u0301","protocols":["a"]}"#,
            r#"{"operation":"kv_put","resource_id":"fixture","key":"雪😀","value":[0,255]}"#,
            r#"{"operation":"kv_put","resource_id":"fixture","key":"x","value":[256]}"#,
            r#"{"operation":"kv_put","resource_id":"fixture","key":"x","key":"y","value":[]}"#,
            r#"{"operation":"list_folder_upload_offers"}"#,
            r#"{"operation":"wait_events","after_sequence":1,"limit":32,"timeout_ms":250,"files_compact_events_v1":true}"#,
            r#"{"operation":"register_app","display_name":"\uD800"}"#,
            r#"{"operation":"ping"} trailing"#,
            r#"{"operation":"unknown"}"#,
            r#"{"operation":null}"#,
            r#"{"operation":1}"#,
            r#"{}"#,
            r#"[]"#,
            r#"null"#,
            r#"["register_app","fixture",["a"]]"#,
            r#"{"operation":"register_app", "display_name":"fixture","#,
        ].into_iter().map(str::to_owned).collect::<Vec<_>>();
        for depth in 116..=136 {
            let nested = format!("{}null{}", "[".repeat(depth), "]".repeat(depth));
            inputs.push(format!(r#"{{"operation":"ping","unknown":{nested}}}"#));
        }
        for input in inputs {
            match (serde_json::from_str::<Request>(&input), decode_request_json(&input)) {
                (Ok(expected), Ok(actual)) => assert_eq!(actual, expected),
                (Err(expected), Err(actual)) => {
                    assert_eq!(actual.classify(), expected.classify());
                    assert_eq!((actual.line(), actual.column()), (expected.line(), expected.column()));
                    assert_eq!(actual.to_string(), expected.to_string());
                }
                _ => panic!("Request boundary changed legacy parse acceptance"),
            }
        }
    }


    #[cfg(unix)]
    #[test]
    fn xdg_endpoint_paths_preserve_absolute_precedence() {
        let root = PathBuf::from(std::path::MAIN_SEPARATOR_STR);
        let runtime = root.join("runtime");
        let config = root.join("config");
        let home = root.join("home");
        assert_eq!(
            unix_endpoint_path(
                Some(runtime.clone().into_os_string()),
                Some(config.clone().into_os_string()),
                Some(home.clone().into_os_string()),
            ),
            Some(runtime.join("centeral").join("endpoint.json")),
        );
        assert_eq!(
            unix_endpoint_path(
                None,
                Some(config.clone().into_os_string()),
                Some(home.into_os_string()),
            ),
            Some(config.join("centeral").join("endpoint.json")),
        );
    }

    #[cfg(unix)]
    #[test]
    fn xdg_endpoint_paths_ignore_empty_and_relative_values() {
        let root = PathBuf::from(std::path::MAIN_SEPARATOR_STR);
        let config = root.join("config");
        let home = root.join("home");
        for runtime in ["", "relative-runtime"] {
            assert_eq!(
                unix_endpoint_path(
                    Some(runtime.into()),
                    Some(config.clone().into_os_string()),
                    Some(home.clone().into_os_string()),
                ),
                Some(config.join("centeral").join("endpoint.json")),
            );
            for invalid_config in ["", "relative-config"] {
                assert_eq!(
                    unix_endpoint_path(
                        Some(runtime.into()),
                        Some(invalid_config.into()),
                        Some(home.clone().into_os_string()),
                    ),
                    Some(home.join(".config").join("centeral").join("endpoint.json")),
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn xdg_endpoint_paths_retain_home_and_fallback() {
        for home in ["", "relative-home"] {
            assert_eq!(
                unix_endpoint_path(None, None, Some(home.into())),
                Some(
                    PathBuf::from(home)
                        .join(".config")
                        .join("centeral")
                        .join("endpoint.json"),
                ),
            );
        }
        assert_eq!(unix_endpoint_path(None, None, None), None);
        assert_eq!(
            unix_endpoint_path(Some("".into()), Some("relative-config".into()), None),
            None,
        );
    }

    #[test]
    fn endpoint_debug_redacts_bearer_token() {
        let token = "a".repeat(64);
        let endpoint = Endpoint {
            port: 41001,
            token: token.clone(),
        };
        let debug = format!("{endpoint:?}");

        assert_eq!(debug, "Endpoint { port: 41001, token: \"<redacted>\" }");
        assert!(!debug.contains(&token));
    }

    struct TestHandler;

    impl Handler for TestHandler {
        async fn handle(&self, app_id: &str, request: Request) -> Response {
            match request {
                Request::Ping => Response::Pong,
                Request::RegisterApp(AppRegistration {
                    display_name,
                    protocols,
                }) => Response::App(AppRecord {
                    id: app_id.into(),
                    display_name,
                    protocols,
                }),
                Request::ListResources => Response::Resources(Vec::new()),
                _ => Response::Applied,
            }
        }
    }

    #[tokio::test]
    async fn client_discovers_authenticates_and_handles_multiple_requests() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        // Local codec/IPC adapter only: no Provider session admission or remote ACK.
        type ExpectedPayloads =
            std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<(String, Vec<u8>)>>>;
        type CatalogCases = std::sync::Arc<
            std::sync::Mutex<
                std::collections::VecDeque<(Request, Vec<live_folder_upload::UploadProfile>)>,
            >,
        >;
        #[derive(serde::Deserialize)]
        #[serde(tag = "operation", rename_all = "snake_case")]
        enum PreviousQuery {
            ListFolderUploadOffers {
                supported_max_chunk_bytes: Option<u32>,
            },
        }
        struct PayloadHandler {
            expected: ExpectedPayloads,
            catalog: CatalogCases,
        }
        impl Handler for PayloadHandler {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                match request {
                    Request::SessionWrite {
                        session_id,
                        payload,
                    } => {
                        let valid = self.expected.lock().is_ok_and(|mut expected| {
                            if app_id == "com.example.calendar"
                                && expected.front().is_some_and(|(session, bytes)| {
                                    *session == session_id && *bytes == payload
                                })
                            {
                                expected.pop_front();
                                true
                            } else {
                                false
                            }
                        });
                        if valid {
                            Response::Applied
                        } else {
                            Response::Error {
                                code: "sampler_payload".into(),
                                message:
                                    "Unexpected sampler payload or validation owner unavailable"
                                        .into(),
                            }
                        }
                    }
                    request @ Request::ListFolderUploadOffers { .. } => {
                        // Real SDK/Server IPC with the preceding query decoder. This
                        // does not emulate a Provider approval or peer discovery.
                        let previous = serde_json::to_value(&request)
                            .ok()
                            .and_then(|value| serde_json::from_value::<PreviousQuery>(value).ok());
                        let valid_old_ceiling = matches!(
                            previous,
                            Some(PreviousQuery::ListFolderUploadOffers {
                                supported_max_chunk_bytes: None | Some(8192) | Some(32768)
                            })
                        );
                        let profiles = self.catalog.lock().ok().and_then(|mut cases| {
                            if app_id != "com.example.calendar"
                                || !valid_old_ceiling
                                || cases
                                    .front()
                                    .is_none_or(|(expected, _)| *expected != request)
                            {
                                return None;
                            }
                            cases.pop_front().map(|(_, profiles)| profiles)
                        });
                        match profiles {
                            Some(profiles) => Response::FolderUploadOffers(
                                profiles
                                    .into_iter()
                                    .map(|profile| live_folder_upload::FolderUploadOffer {
                                        resource: protocol::ResourceRecord {
                                            key: protocol::ResourceKey {
                                                app_id: app_id.into(),
                                                resource_id: "folder".into(),
                                            },
                                            display_name: "Owned fixture".into(),
                                            kind: protocol::ResourceKind::Hyperdrive,
                                            public_key: "c".repeat(64),
                                            metadata: Default::default(),
                                        },
                                        descriptor: live_folder_catalog::ExportDescriptor {
                                            version: 1,
                                            export_id: "owned-export".into(),
                                            export_revision: 1,
                                            protocol: live_folder::PROTOCOL.into(),
                                            host_account: "a".repeat(64),
                                            host_device: "b".repeat(64),
                                            resource_public_key: "c".repeat(64),
                                            root: live_folder::ROOT_HANDLE.into(),
                                            state: live_folder_catalog::ExportState::Active,
                                        },
                                        profile,
                                    })
                                    .collect(),
                            ),
                            None => Response::Error {
                                code: "catalog_fixture".into(),
                                message: "Original catalog query changed".into(),
                            },
                        }
                    }
                    request => TestHandler.handle(app_id, request).await,
                }
            }
        }
        let mut payload_calls = Vec::with_capacity(8);
        for round in 0..4u64 {
            for (label, profile, size) in [
                (
                    "session_write_8k",
                    live_folder_upload::UploadProfile::LegacyV1,
                    8192usize,
                ),
                (
                    "session_write_32k",
                    live_folder_upload::UploadProfile::streaming_with_chunk_bytes(
                        live_folder_upload::STREAM_CHUNK_BYTES,
                    )
                    .unwrap(),
                    32768usize,
                ),
            ] {
                let request = live_folder_upload::Request {
                    id: round + 2,
                    command: live_folder_upload::Command::Chunk {
                        operation: 1,
                        offset: round * size as u64,
                        bytes: (0..size).map(|index| (index % 256) as u8).collect(),
                    },
                };
                let encoded = request.encode_for(&profile).unwrap();
                assert_eq!(encoded.len(), size + 33);
                payload_calls.push((label, round, size, encoded));
            }
        }
        let expected: ExpectedPayloads = std::sync::Arc::new(std::sync::Mutex::new(
            payload_calls
                .iter()
                .map(|(label, _, _, bytes)| ((*label).to_owned(), bytes.clone()))
                .collect(),
        ));
        let base8 = live_folder_upload::UploadProfile::streaming();
        let base32 = live_folder_upload::UploadProfile::streaming_with_chunk_bytes(
            live_folder_upload::STREAM_CHUNK_BYTES,
        )
        .unwrap();
        let large = live_folder_upload::UploadProfile::large_chunks();
        let query = |ceiling, extension| Request::ListFolderUploadOffers {
            supported_max_chunk_bytes: ceiling,
            include_large_chunks: extension,
        };
        let catalog: CatalogCases =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
                (query(None, None), vec![base8]),
                (query(Some(32768), None), vec![base32]),
                (query(Some(32768), Some(true)), vec![base8]),
                (query(Some(32768), Some(true)), vec![base32]),
                (query(Some(32768), None), vec![large]),
                (query(Some(32768), Some(true)), vec![base32, large]),
                (query(Some(32768), Some(true)), vec![large]),
            ])));
        let server = Server::bind(
            &endpoint,
            PayloadHandler {
                expected: expected.clone(),
                catalog: catalog.clone(),
            },
        )
        .await
        .unwrap();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(server.run_until(async move {
            let _ = stopped.await;
        }));
        let mut samples = Vec::with_capacity(16);
        let mut payload_samples = Vec::with_capacity(8);
        let mut catalog_checks = 0usize;
        // Keep ordinary failures outside assertions until the original server
        // has joined, retaining every completed sample even on the first error.
        let exercise: std::result::Result<(), String> = async {
            let client = Client::connect_to("com.example.calendar", &endpoint)
                .await.map_err(|error| error.to_string())?;
            if client.request(Request::Ping).await.map_err(|error| error.to_string())? != Response::Pong {
                return Err("discovered client Ping did not return Pong".into());
            }
            let app = client.register_app("Calendar", vec!["calendar.sync".into()])
                .await.map_err(|error| error.to_string())?;
            if app.id != "com.example.calendar" {
                return Err("registered app identity changed".into());
            }
            if !client.list_resources().await.map_err(|error| error.to_string())?.is_empty() {
                return Err("original resource list was not empty".into());
            }
            // Upload uses an original pinned endpoint, not per-call discovery.
            // Read only this test's endpoint; never print its bearer credentials.
            let original: Endpoint = serde_json::from_slice(
                &std::fs::read(&endpoint).map_err(|error| error.to_string())?,
            ).map_err(|error| error.to_string())?;
            let pinned = Client::from_pinned_endpoint("com.example.calendar", original)
                .map_err(|error| error.to_string())?;
            for round in 0..8 {
                for (operation, request) in [("ping", Request::Ping), ("list_resources", Request::ListResources)] {
                    let started = std::time::Instant::now();
                    let response = pinned.request(request).await;
                    let elapsed_us = started.elapsed().as_micros();
                    let checked = match (operation, response) {
                        ("ping", Ok(Response::Pong)) => Ok(()),
                        ("list_resources", Ok(Response::Resources(rows))) if rows.is_empty() => Ok(()),
                        (_, Ok(_)) => Err("unexpected response variant or nonempty resources".to_string()),
                        (_, Err(error)) => Err(error.to_string()),
                    };
                    samples.push(serde_json::json!({
                        "operation":operation,"round":round,"elapsed_us":elapsed_us,
                        "response_valid":checked.is_ok(),"error":checked.as_ref().err(),
                    }));
                    checked?;
                }
            }
            for (operation, round, payload_bytes, encoded) in &payload_calls {
                // Codec preparation and the caller's copy are outside this IPC interval.
                let payload = encoded.clone();
                let started = std::time::Instant::now();
                let response = pinned.session_write(operation, payload).await;
                let elapsed_us = started.elapsed().as_micros();
                let checked = response.map_err(|error| error.to_string());
                payload_samples.push(serde_json::json!({
                    "operation":operation,"round":round,"payload_bytes":payload_bytes,"frame_bytes":encoded.len(),
                    "elapsed_us":elapsed_us,"response_valid":checked.is_ok(),"error":checked.as_ref().err(),
                }));
                checked?;
            }
            // These compatibility calls are not latency samples and do not
            // change either original16-small or8-payload sample population.
            for (ordinal, expected_profile) in [base8, base32, base8, base32, large, large, large].into_iter().enumerate() {
                let result = match ordinal {
                    0 => pinned.folder_upload_offers().await,
                    1 | 4 => pinned.folder_upload_offers_with_chunk_limit(32768).await,
                    _ => pinned.folder_upload_offers_with_large_chunks().await,
                };
                let valid = if matches!(ordinal, 4 | 5) {
                    matches!(result, Err(Error::Protocol(_)))
                } else {
                    result.is_ok_and(|entries| entries.len() == 1 && entries[0].profile == expected_profile)
                };
                if !valid { return Err("catalog compatibility/correlation assertion failed".into()); }
                catalog_checks += 1;
            }
            Ok(())
        }.await;
        let shutdown_delivered = shutdown.send(()).is_ok();
        let joined = task
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
        let endpoint_removed = !endpoint.exists();
        let payloads_unconsumed = expected.lock().ok().map(|pending| pending.len());
        let catalog_unconsumed = catalog.lock().ok().map(|pending| pending.len());
        // One bounded report through the existing test log, after actual join.
        // No latency threshold, discarded first sample, retry or socket surrogate.
        eprintln!(
            "sdk_local_request_samples={}",
            serde_json::json!({
                "schema":1,"unit":"microseconds","samples":samples,
                "expected_samples":16,"payload_samples":payload_samples,"expected_payload_samples":8,
                "payloads_unconsumed":payloads_unconsumed,"exercise_error":exercise.as_ref().err(),
                "shutdown_delivered":shutdown_delivered,"server_join_error":joined.as_ref().err(),
                "endpoint_removed":endpoint_removed,"catalog_compatibility_checks":catalog_checks,
                "catalog_cases_unconsumed":catalog_unconsumed,
                "semantics":"real pinned SDK Client/Server; fresh TCP per request; trivial handler; excludes setup and endpoint discovery; not physical throughput or delayed-ACK attribution",
                "payload_semantics":"actual upload codec frames through SessionWrite JSON IPC with exact handler byte validation; excludes codec preparation; no Provider admission/event/storage/remote-ACK or optimized-product throughput claim",
            })
        );
        assert!(exercise.is_ok(), "SDK exercise failed: {exercise:?}");
        assert_eq!(samples.len(), 16);
        assert_eq!(payload_samples.len(), 8);
        assert_eq!(
            payloads_unconsumed,
            Some(0),
            "handler did not validate every original payload"
        );
        assert_eq!(catalog_checks, 7);
        assert_eq!(catalog_unconsumed, Some(0));
        assert!(
            shutdown_delivered,
            "original server ended before ordinary shutdown"
        );
        assert!(
            joined.is_ok(),
            "original server did not join cleanly: {joined:?}"
        );
        assert!(
            endpoint_removed,
            "original server endpoint remains after join"
        );
    }

    #[tokio::test]
    async fn pinned_session_write_transport_conditions_preserve_payloads() {
        use crate::framing::TestTransportMode;
        type ExpectedFrames = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<Vec<u8>>>>;
        const APP: &str = "com.example.transport-sample";
        const SESSION: &str = "original-sample-session";
        struct ExactPayloadHandler {
            expected: ExpectedFrames,
        }
        impl Handler for ExactPayloadHandler {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                match request {
                    Request::SessionWrite {
                        session_id,
                        payload,
                    } => {
                        let valid = self.expected.lock().is_ok_and(|mut expected| {
                            if app_id == APP
                                && session_id == SESSION
                                && expected.front().is_some_and(|bytes| *bytes == payload)
                            {
                                expected.pop_front();
                                true
                            } else {
                                false
                            }
                        });
                        if valid {
                            Response::Applied
                        } else {
                            Response::Error {
                                code: "transport_sample_payload".into(),
                                message:
                                    "Unexpected original payload or validation owner unavailable"
                                        .into(),
                            }
                        }
                    }
                    request => TestHandler.handle(app_id, request).await,
                }
            }
        }
        // Codec preparation and the exact same frame population precede all
        // conditions. There is one operation in flight, without retries.
        let mut calls = Vec::with_capacity(8);
        for round in 0..4u64 {
            for (size, offset) in [
                (65503usize, round * 65503),
                (8449, 16 * 1024 * 1024 + 1 - 8449),
            ] {
                let request = live_folder_upload::Request {
                    id: 2 + round * 2 + u64::from(size == 8449),
                    command: live_folder_upload::Command::Chunk {
                        operation: 1,
                        offset,
                        bytes: (0..size).map(|index| (index % 256) as u8).collect(),
                    },
                };
                let frame = request
                    .encode_for(&live_folder_upload::UploadProfile::large_chunks())
                    .unwrap();
                assert_eq!(frame.len(), size + 33);
                calls.push((round, size, frame));
            }
        }
        let conditions = [
            ("separate_writes", TestTransportMode::Baseline),
            ("coalesced_writes", TestTransportMode::Coalesced),
            ("nodelay_separate_writes", TestTransportMode::NoDelay),
        ];
        let mut samples = Vec::with_capacity(24);
        let mut closures = Vec::with_capacity(3);
        let mut first_error = None;
        let mut failed_condition = None;
        for (condition, mode) in conditions {
            let temp = match tempfile::tempdir() {
                Ok(temp) => temp,
                Err(error) => {
                    failed_condition = Some(condition);
                    first_error = Some(error.to_string());
                    break;
                }
            };
            let endpoint = temp.path().join("endpoint.json");
            let expected: ExpectedFrames = std::sync::Arc::new(std::sync::Mutex::new(
                calls.iter().map(|(_, _, frame)| frame.clone()).collect(),
            ));
            let server = match Server::bind(
                &endpoint,
                ExactPayloadHandler {
                    expected: expected.clone(),
                },
            )
            .await
            {
                Ok(server) => server.with_test_transport(mode),
                Err(error) => {
                    failed_condition = Some(condition);
                    first_error = Some(error.to_string());
                    break;
                }
            };
            let (shutdown, stopped) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(server.run_until(async move {
                let _ = stopped.await;
            }));
            let exercise: std::result::Result<(), String> = async {
                // The same authenticated endpoint and app are pinned throughout
                // this condition; each measured request still creates fresh TCP.
                let original: Endpoint = serde_json::from_slice(
                    &std::fs::read(&endpoint).map_err(|error| error.to_string())?,
                )
                .map_err(|error| error.to_string())?;
                let pinned = Client::from_pinned_endpoint(APP, original.clone())
                    .map_err(|error| error.to_string())?
                    .with_test_transport(mode);
                if pinned
                    .request(Request::Ping)
                    .await
                    .map_err(|error| error.to_string())?
                    != Response::Pong
                {
                    return Err("original endpoint Ping did not return Pong".into());
                }
                let app = pinned
                    .register_app(
                        "Transport sample",
                        vec![live_folder_upload::PROTOCOL.into()],
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                if app.id != APP
                    || app.display_name != "Transport sample"
                    || app.protocols != vec![live_folder_upload::PROTOCOL.to_owned()]
                {
                    return Err("original application registration changed".into());
                }
                for (round, payload_bytes, frame) in &calls {
                    // Encoding, envelope-size inspection, and this caller copy
                    // are outside the interval. Actual Client serialization is in it.
                    let payload = frame.clone();
                    let envelope = protocol::Envelope {
                        token: original.token.clone(),
                        app_id: APP.into(),
                        request: Request::SessionWrite {
                            session_id: SESSION.into(),
                            payload: frame.clone(),
                        },
                    };
                    let json_body_bytes = serde_json::to_vec(&envelope)
                        .map_err(|error| error.to_string())?
                        .len();
                    drop(envelope);
                    let started = std::time::Instant::now();
                    let response = pinned.session_write(SESSION, payload).await;
                    let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).ok();
                    let checked = response.map_err(|error| error.to_string()).and_then(|()| {
                        elapsed_ns
                            .map(|_| ())
                            .ok_or_else(|| "sample duration exceeds u64 nanoseconds".into())
                    });
                    samples.push(serde_json::json!({
                        "condition":condition,"round":round,"payload_bytes":payload_bytes,
                        "upload_frame_bytes":frame.len(),"ipc_json_body_bytes":json_body_bytes,
                        "ipc_length_prefix_bytes":4,"elapsed_ns":elapsed_ns,
                        "response_valid":checked.is_ok(),"error":checked.as_ref().err(),
                    }));
                    checked?;
                }
                Ok(())
            }
            .await;
            // Always settle this exact original server before the next condition
            // or any outcome assertion/report. No cancellation masquerades as join.
            let shutdown_delivered = shutdown.send(()).is_ok();
            let joined = task
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));
            let endpoint_removed = !endpoint.exists();
            let unconsumed = expected.lock().ok().map(|pending| pending.len());
            let condition_error = exercise
                .as_ref()
                .err()
                .cloned()
                .or_else(|| {
                    (!shutdown_delivered).then(|| "original shutdown receiver unavailable".into())
                })
                .or_else(|| joined.as_ref().err().cloned())
                .or_else(|| {
                    (!endpoint_removed).then(|| "original endpoint remains after join".into())
                })
                .or_else(|| {
                    (unconsumed != Some(0))
                        .then(|| "original payload queue not fully validated".into())
                });
            // Preserve and identify cleanup evidence without reading its contents.
            let retained_directory = if !endpoint_removed || joined.is_err() {
                Some(temp.keep())
            } else {
                None
            };
            closures.push(serde_json::json!({
                "condition":condition,"exercise_error":exercise.as_ref().err(),
                "shutdown_delivered":shutdown_delivered,"server_join_error":joined.as_ref().err(),
                "endpoint_removed":endpoint_removed,"payloads_unconsumed":unconsumed,
                "retained_directory":retained_directory,
            }));
            if let Some(error) = condition_error {
                failed_condition = Some(condition);
                first_error = Some(error);
                break;
            }
        }
        eprintln!(
            "sdk_transport_condition_samples={}",
            serde_json::json!({
                "schema":1,"unit":"nanoseconds","condition_order":conditions.map(|(name, _)| name),
                "samples":samples,"expected_samples":24,"server_closures":closures,
                "expected_server_closures":3,"first_error":first_error,"failed_condition":failed_condition,
                "untimed_setup_requests_per_condition":2,
                "semantics":"real pinned SDK Client/Server; three serial isolated instances; fresh authenticated TCP per call; exact FIFO bytes and Applied; no retries or timing thresholds",
                "timing":"Client connect, optional NODELAY on both sockets, request serialization/write, server read/auth/handler/response, and client read; codec preparation and caller clone excluded",
                "coalesced":"same serialization passes and byte permits; one contiguous prefix+JSON buffer and socket write, including its allocation/copy cost; flush and reads unchanged",
                "limitations":"four repeats per size per condition in fixed order; not statistical significance, Provider/session admission, remote ACK, Store durability, LAN, RTT attribution, or production maximum throughput",
            })
        );
        assert!(
            first_error.is_none(),
            "transport experiment failed: {first_error:?}"
        );
        assert_eq!(samples.len(), 24);
        assert_eq!(closures.len(), 3);
    }

    struct OversizedHandler;

    impl Handler for OversizedHandler {
        async fn handle(&self, _app_id: &str, request: Request) -> Response {
            match request {
                Request::ListResources => Response::Value(Some(vec![255; 5 * 1024 * 1024])),
                _ => Response::Applied,
            }
        }
    }

    #[tokio::test]
    async fn oversized_responses_return_a_protocol_rejection() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let server = Server::bind(&endpoint, OversizedHandler).await.unwrap();
        let task = tokio::spawn(server.run());
        let client = Client::connect_to("com.example.large-response", &endpoint)
            .await
            .unwrap();

        let error = client.request(Request::ListResources).await.err().unwrap();
        assert!(matches!(
            error,
            Error::Rejected { code, .. } if code == "response_too_large"
        ));
        task.abort();
    }

    #[tokio::test]
    async fn malformed_app_ids_fail_before_connecting() {
        let error = Client::connect_to("", "missing").await.err().unwrap();
        assert!(matches!(error, Error::InvalidAppId(_)));
    }

    #[tokio::test]
    async fn second_server_cannot_take_over_live_endpoint() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let first = Server::bind(&endpoint, TestHandler).await.unwrap();
        let task = tokio::spawn(first.run());

        // Give the accept loop a scheduling point before probing it.
        tokio::task::yield_now().await;
        let error = Server::bind(&endpoint, TestHandler).await.err().unwrap();
        assert!(
            matches!(error, Error::AlreadyRunning),
            "wrong bind error: {error:?}"
        );
        task.abort();
    }

    #[tokio::test]
    async fn second_server_cannot_take_over_bound_endpoint_before_run() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let first = Server::bind(&endpoint, TestHandler).await.unwrap();

        let error = Server::bind(&endpoint, TestHandler).await.err().unwrap();
        assert!(
            matches!(error, Error::AlreadyRunning),
            "wrong bind error: {error:?}"
        );
        drop(first);

        Server::bind(&endpoint, TestHandler).await.unwrap();
    }

    #[tokio::test]
    async fn stale_endpoint_is_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        std::fs::write(&endpoint, r#"{"port":1,"token":"dead"}"#).unwrap();
        let server = Server::bind(&endpoint, TestHandler).await.unwrap();
        assert_ne!(server.port().unwrap(), 1);
    }

    #[tokio::test]
    async fn unresponsive_endpoint_is_replaced_instead_of_hanging_startup() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stale_port = listener.local_addr().unwrap().port();
        std::fs::write(
            &endpoint,
            serde_json::to_vec(&Endpoint {
                port: stale_port,
                token: "a".repeat(64),
            })
            .unwrap(),
        )
        .unwrap();
        let hang = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });

        let server = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            Server::bind(&endpoint, TestHandler),
        )
        .await
        .expect("endpoint probe must be bounded")
        .unwrap();
        assert_ne!(server.port().unwrap(), stale_port);
        hang.abort();
    }

    #[tokio::test]
    async fn malformed_endpoint_is_a_protocol_error() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        std::fs::write(&endpoint, r#"{"port":1234,"token":"short"}"#).unwrap();
        let error = Client::connect_to("com.example.app", &endpoint)
            .await
            .err()
            .unwrap();
        assert!(matches!(error, Error::Protocol(_)));
    }

    #[tokio::test]
    async fn oversized_endpoint_is_a_protocol_error() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        std::fs::write(&endpoint, vec![b'x'; 4 * 1024 + 1]).unwrap();
        let error = Client::connect_to("com.example.app", &endpoint)
            .await
            .err()
            .unwrap();
        assert!(matches!(error, Error::Protocol(_)));
    }
}
