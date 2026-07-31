//! SDK for local applications using Centeral as their single P2P control plane.

#![forbid(unsafe_code)]

mod client;
mod error;
mod framing;
pub mod protocol;
mod server;

pub use client::Client;
pub use error::{Error, Result};
pub use server::{Handler, Server};

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Endpoint {
    pub version: u16,
    pub port: u16,
    pub token: String,
}

pub fn default_endpoint_path() -> PathBuf {
    directories::BaseDirs::new()
        .map(|dirs| {
            dirs.runtime_dir()
                .unwrap_or_else(|| dirs.config_dir())
                .join("centeral")
        })
        .unwrap_or_else(|| PathBuf::from("."))
        .join("endpoint.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{EntryKind, EntryRecord, EntryRegistration, Request, Response};

    struct TestHandler;

    #[async_trait::async_trait]
    impl Handler for TestHandler {
        async fn handle(&self, app_id: &str, request: Request) -> Response {
            match request {
                Request::Ping => Response::Pong,
                Request::RegisterEntry(EntryRegistration {
                    namespace,
                    display_name,
                    kind,
                }) => Response::Entry(EntryRecord {
                    namespace,
                    display_name,
                    kind,
                    public_key: "00".repeat(32),
                    owner_app: app_id.into(),
                }),
                Request::ListEntries => Response::Entries(Vec::new()),
                _ => Response::Applied,
            }
        }
    }

    #[tokio::test]
    async fn client_discovers_authenticates_and_reuses_connection() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let server = Server::bind(&endpoint, TestHandler).await.unwrap();
        let task = tokio::spawn(server.run());
        let client = Client::connect_to("com.example.calendar", &endpoint)
            .await
            .unwrap();
        assert_eq!(client.request(Request::Ping).await.unwrap(), Response::Pong);
        let entry = client
            .register_entry("general.calendar", "Calendar", EntryKind::Kv)
            .await
            .unwrap();
        assert_eq!(entry.owner_app, "com.example.calendar");
        assert_eq!(client.list_entries().await.unwrap(), []);
        task.abort();
    }

    #[tokio::test]
    async fn malformed_app_ids_fail_before_connecting() {
        let error = Client::connect_to("BAD APP", "missing")
            .await
            .err()
            .unwrap();
        assert!(matches!(error, Error::InvalidAppId(_)));
    }
}
