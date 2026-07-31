use crate::framing::{read_json, write_json};
use crate::protocol::{
    EntryKind, EntryRecord, EntryRegistration, Envelope, GroupRecord, IPC_VERSION, Request,
    Response, validate_app_id, validate_namespace,
};
use crate::{Endpoint, Error, Result, default_endpoint_path};
use std::path::Path;
use tokio::net::TcpStream;
use tokio::sync::Mutex;

/// Lightweight client used by calendar, contact, file, and other local apps.
pub struct Client {
    app_id: String,
    token: String,
    stream: Mutex<TcpStream>,
}

impl Client {
    pub async fn connect(app_id: impl Into<String>) -> Result<Self> {
        Self::connect_to(app_id, default_endpoint_path()).await
    }

    pub async fn connect_to(
        app_id: impl Into<String>,
        endpoint_path: impl AsRef<Path>,
    ) -> Result<Self> {
        let app_id = app_id.into();
        if !validate_app_id(&app_id) {
            return Err(Error::InvalidAppId(app_id));
        }
        let bytes = tokio::fs::read(endpoint_path)
            .await
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => Error::NotRunning,
                _ => Error::Io(error),
            })?;
        let endpoint: Endpoint = serde_json::from_slice(&bytes)?;
        if endpoint.version != IPC_VERSION {
            return Err(Error::Protocol(format!(
                "unsupported endpoint version {}",
                endpoint.version
            )));
        }
        let stream = TcpStream::connect(("127.0.0.1", endpoint.port))
            .await
            .map_err(|_| Error::NotRunning)?;
        Ok(Self {
            app_id,
            token: endpoint.token,
            stream: Mutex::new(stream),
        })
    }

    pub async fn request(&self, request: Request) -> Result<Response> {
        let envelope = Envelope {
            version: IPC_VERSION,
            token: self.token.clone(),
            app_id: self.app_id.clone(),
            request,
        };
        let mut stream = self.stream.lock().await;
        write_json(&mut *stream, &envelope).await?;
        match read_json(&mut *stream).await? {
            Response::Error { code, message } => Err(Error::Rejected { code, message }),
            response => Ok(response),
        }
    }

    pub async fn register_entry(
        &self,
        namespace: impl Into<String>,
        display_name: impl Into<String>,
        kind: EntryKind,
    ) -> Result<EntryRecord> {
        let namespace = namespace.into();
        if !validate_namespace(&namespace) {
            return Err(Error::InvalidNamespace(namespace));
        }
        match self
            .request(Request::RegisterEntry(EntryRegistration {
                namespace,
                display_name: display_name.into(),
                kind,
            }))
            .await?
        {
            Response::Entry(entry) => Ok(entry),
            response => Err(Error::Protocol(format!(
                "unexpected response: {response:?}"
            ))),
        }
    }

    pub async fn list_entries(&self) -> Result<Vec<EntryRecord>> {
        match self.request(Request::ListEntries).await? {
            Response::Entries(entries) => Ok(entries),
            response => Err(Error::Protocol(format!(
                "unexpected response: {response:?}"
            ))),
        }
    }

    pub async fn kv_put(&self, namespace: &str, key: &str, value: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::KvPut {
            namespace: namespace.into(),
            key: key.into(),
            value,
        })
        .await
    }

    pub async fn kv_get(&self, namespace: &str, key: &str) -> Result<Option<Vec<u8>>> {
        match self
            .request(Request::KvGet {
                namespace: namespace.into(),
                key: key.into(),
            })
            .await?
        {
            Response::Value(value) => Ok(value),
            response => Err(Error::Protocol(format!(
                "unexpected response: {response:?}"
            ))),
        }
    }

    pub async fn kv_delete(&self, namespace: &str, key: &str) -> Result<()> {
        self.expect_applied(Request::KvDelete {
            namespace: namespace.into(),
            key: key.into(),
        })
        .await
    }

    pub async fn file_put(&self, namespace: &str, path: &str, bytes: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::FilePut {
            namespace: namespace.into(),
            path: path.into(),
            bytes,
        })
        .await
    }

    pub async fn file_get(&self, namespace: &str, path: &str) -> Result<Option<Vec<u8>>> {
        match self
            .request(Request::FileGet {
                namespace: namespace.into(),
                path: path.into(),
            })
            .await?
        {
            Response::Value(value) => Ok(value),
            response => Err(Error::Protocol(format!(
                "unexpected response: {response:?}"
            ))),
        }
    }

    pub async fn file_delete(&self, namespace: &str, path: &str) -> Result<()> {
        self.expect_applied(Request::FileDelete {
            namespace: namespace.into(),
            path: path.into(),
        })
        .await
    }

    pub async fn list_groups(&self) -> Result<Vec<GroupRecord>> {
        match self.request(Request::ListGroups).await? {
            Response::Groups(groups) => Ok(groups),
            response => Err(Error::Protocol(format!(
                "unexpected response: {response:?}"
            ))),
        }
    }

    pub async fn notify(&self, title: impl Into<String>, body: impl Into<String>) -> Result<()> {
        self.expect_applied(Request::Notify {
            title: title.into(),
            body: body.into(),
        })
        .await
    }

    async fn expect_applied(&self, request: Request) -> Result<()> {
        match self.request(request).await? {
            Response::Applied => Ok(()),
            response => Err(Error::Protocol(format!(
                "unexpected response: {response:?}"
            ))),
        }
    }
}
