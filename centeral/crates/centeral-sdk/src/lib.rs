//! SDK for local applications using Centeral as their single P2P control plane.

#![forbid(unsafe_code)]

mod client;
mod error;
mod framing;
pub mod protocol;
mod server;

pub use client::Client;
pub use error::{Error, Result};
pub use protocol::ValueRange;
pub use server::{Handler, Server};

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

pub fn default_endpoint_path() -> PathBuf {
    #[cfg(unix)]
    {
        if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR") {
            return PathBuf::from(path).join("centeral").join("endpoint.json");
        }
        if let Some(path) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(path).join("centeral").join("endpoint.json");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("centeral")
                .join("endpoint.json");
        }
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
        let server = Server::bind(&endpoint, TestHandler).await.unwrap();
        let task = tokio::spawn(server.run());
        let client = Client::connect_to("com.example.calendar", &endpoint)
            .await
            .unwrap();
        assert_eq!(client.request(Request::Ping).await.unwrap(), Response::Pong);
        let app = client
            .register_app("Calendar", vec!["calendar.sync".into()])
            .await
            .unwrap();
        assert_eq!(app.id, "com.example.calendar");
        assert_eq!(client.list_resources().await.unwrap(), []);
        task.abort();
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
