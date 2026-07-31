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
    use protocol::{AppRecord, AppRegistration, Request, Response};

    struct TestHandler;

    #[async_trait::async_trait]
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
    async fn client_discovers_authenticates_and_reuses_connection() {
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

    #[tokio::test]
    async fn malformed_app_ids_fail_before_connecting() {
        let error = Client::connect_to("", "missing").await.err().unwrap();
        assert!(matches!(error, Error::InvalidAppId(_)));
    }
}
