use crate::framing::{read_json, write_json};
use crate::protocol::{Envelope, IPC_VERSION, Request, Response, validate_app_id};
use crate::{Endpoint, Error, Result};
use async_trait::async_trait;
use rand::RngCore;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};

#[async_trait]
pub trait Handler: Send + Sync + 'static {
    async fn handle(&self, app_id: &str, request: Request) -> Response;
}

pub struct Server<H> {
    listener: TcpListener,
    endpoint_path: PathBuf,
    token: String,
    handler: Arc<H>,
}

impl<H: Handler> Server<H> {
    pub async fn bind(endpoint_path: impl Into<PathBuf>, handler: H) -> Result<Self> {
        let endpoint_path = endpoint_path.into();
        if let Some(parent) = endpoint_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut secret = [0; 32];
        rand::rngs::OsRng.fill_bytes(&mut secret);
        let token = hex::encode(secret);
        let endpoint = Endpoint {
            version: IPC_VERSION,
            port: listener.local_addr()?.port(),
            token: token.clone(),
        };
        write_endpoint(&endpoint_path, &endpoint).await?;
        Ok(Self {
            listener,
            endpoint_path,
            token,
            handler: Arc::new(handler),
        })
    }

    pub fn port(&self) -> Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }

    pub async fn run(self) -> Result<()> {
        loop {
            let (stream, _) = self.listener.accept().await?;
            let token = self.token.clone();
            let handler = self.handler.clone();
            tokio::spawn(async move {
                let _ = serve_connection(stream, &token, handler).await;
            });
        }
    }
}

impl<H> Drop for Server<H> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.endpoint_path);
    }
}

async fn serve_connection<H: Handler>(
    mut stream: TcpStream,
    token: &str,
    handler: Arc<H>,
) -> Result<()> {
    loop {
        let envelope: Envelope = match read_json(&mut stream).await {
            Ok(envelope) => envelope,
            Err(Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let response = if envelope.version != IPC_VERSION {
            rejected("version", "unsupported IPC version")
        } else if envelope.token != token {
            rejected("authentication", "invalid endpoint token")
        } else if !validate_app_id(&envelope.app_id) {
            rejected("app_id", "invalid app id")
        } else {
            handler.handle(&envelope.app_id, envelope.request).await
        };
        write_json(&mut stream, &response).await?;
    }
}

fn rejected(code: &str, message: &str) -> Response {
    Response::Error {
        code: code.into(),
        message: message.into(),
    }
}

async fn write_endpoint(path: &Path, endpoint: &Endpoint) -> Result<()> {
    let bytes = serde_json::to_vec(endpoint)?;
    #[cfg(unix)]
    {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        use tokio::io::AsyncWriteExt;
        let mut file = options.open(path).await?;
        file.write_all(&bytes).await?;
        file.flush().await?;
    }
    #[cfg(not(unix))]
    tokio::fs::write(path, bytes).await?;
    Ok(())
}
