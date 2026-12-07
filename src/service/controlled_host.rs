//! Owned client for the shared local host. Control reads never share stdin IO.
use centeral_sdk::host_control::{
    CONTROL_VERSION, ControlFrame, HostEndpoint, read_control_frame, write_control_frame,
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Duration, Instant};

pub(super) struct HostControl {
    session_id: String,
    generation: String,
    begun: std::sync::atomic::AtomicBool,
    writes: mpsc::Sender<(ControlFrame, oneshot::Sender<Result<(), String>>)>,
    frames: mpsc::Receiver<Result<ControlFrame, String>>,
    reader: tokio::task::JoinSet<()>,
}

impl HostControl {
    pub(super) async fn connect(
        endpoint: &HostEndpoint,
        session_id: &str,
        generation: &str,
    ) -> Result<Self, String> {
        let socket = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, endpoint.port))
            .await
            .map_err(|error| error.to_string())?;
        socket
            .set_nodelay(true)
            .map_err(|error| error.to_string())?;
        let (mut input, mut writer) = socket.into_split();
        let (sender, frames) = mpsc::channel(2);
        let mut reader = tokio::task::JoinSet::new();
        reader.spawn(async move {
            loop {
                // This frame future is never abandoned and resumed on this stream.
                let frame = match read_control_frame(&mut input).await {
                    Ok(Some(frame)) => Ok(frame),
                    Ok(None) => {
                        Err("local host control closed before cleanup was confirmed".into())
                    }
                    Err(error) => Err(error.to_string()),
                };
                let failed = frame.is_err();
                if sender.send(frame).await.is_err() || failed {
                    break;
                }
            }
        });
        let (writes, mut requests) =
            mpsc::channel::<(ControlFrame, oneshot::Sender<Result<(), String>>)>(1);
        reader.spawn(async move {
            while let Some((frame, complete)) = requests.recv().await {
                // A cancelled caller only drops its receipt; this task retains
                // the complete write, so the next Cancel frame never interleaves.
                let result = write_control_frame(&mut writer, &frame)
                    .await
                    .map_err(|error| error.to_string());
                let failed = result.is_err();
                let _ = complete.send(result);
                if failed {
                    break;
                }
            }
        });
        Ok(Self {
            session_id: session_id.into(),
            generation: generation.into(),
            begun: std::sync::atomic::AtomicBool::new(false),
            writes,
            frames,
            reader,
        })
    }

    async fn send(&self, frame: ControlFrame) -> Result<(), String> {
        let (complete, receipt) = oneshot::channel();
        let begins = matches!(frame, ControlFrame::Begin { .. });
        self.writes
            .send((frame, complete))
            .await
            .map_err(|_| "local host control writer stopped".to_string())?;
        if begins {
            self.begun.store(true, std::sync::atomic::Ordering::Release);
        }
        receipt
            .await
            .map_err(|_| "local host control write was not observed".to_string())?
    }

    async fn next(&mut self) -> Result<ControlFrame, String> {
        let frame = self
            .frames
            .recv()
            .await
            .ok_or_else(|| "local host control reader stopped".to_string())??;
        if frame.identity() != (self.session_id.as_str(), self.generation.as_str()) {
            return Err("local host returned a different session generation".into());
        }
        Ok(frame)
    }

    pub(super) async fn admit(
        &mut self,
        endpoint: &HostEndpoint,
        local_echo: bool,
        deadline: Instant,
        abort: &mut watch::Receiver<bool>,
    ) -> Result<TcpStream, String> {
        let setup = async {
            self.send(ControlFrame::Begin {
                version: CONTROL_VERSION,
                session_id: self.session_id.clone(),
                attempt: self.generation.clone(),
                capability: endpoint.capability.clone(),
                local_echo,
            })
            .await?;
            let frame = self.next().await?;
            let ControlFrame::ReadyData { port, token, .. } = frame else {
                return Err("local host did not offer a data attachment".into());
            };
            let mut data = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .map_err(|error| error.to_string())?;
            data.set_nodelay(true).map_err(|error| error.to_string())?;
            data.write_all(token.as_bytes())
                .await
                .map_err(|error| error.to_string())?;
            self.send(ControlFrame::Start {
                session_id: self.session_id.clone(),
                attempt: self.generation.clone(),
            })
            .await?;
            match self.next().await? {
                ControlFrame::Started { .. } => Ok(data),
                _ => Err("local host did not confirm process ownership".into()),
            }
        };
        // Reader and writer tasks retain complete frames if this admission waiter
        // is cancelled. The same owner can then send Cancel and observe cleanup.
        tokio::select! {
            biased;
            _ = super::controlled::cancelled(abort) => Err("terminal admission cancelled".into()),
            result = tokio::time::timeout_at(deadline, setup) => result.map_err(|_| "local host admission timed out".to_string())?,
        }
    }

    pub(super) async fn cleanup(
        &mut self,
        cancel: bool,
    ) -> Result<(centeral_sdk::host_control::CleanupReason, Option<String>), String> {
        if !self.begun.load(std::sync::atomic::Ordering::Acquire) {
            // No Begin was ever queued, so this control connection cannot own a
            // child or token listener. Closing it requires no invented host ACK.
            return Ok((centeral_sdk::host_control::CleanupReason::Cancelled, None));
        }
        let send_error = if cancel {
            self.send(ControlFrame::Cancel {
                session_id: self.session_id.clone(),
                attempt: self.generation.clone(),
            })
            .await
            .err()
        } else {
            None
        };
        loop {
            match self.next().await {
                Ok(ControlFrame::CleanupComplete { reason, error, .. }) => {
                    return Ok((reason, error));
                }
                Ok(ControlFrame::ReadyData { .. } | ControlFrame::Started { .. }) => {}
                Ok(_) => return Err("unexpected local host lifecycle response".into()),
                Err(error) => return Err(send_error.unwrap_or(error)),
            }
        }
    }

    pub(super) async fn retire(mut self) {
        drop(self.writes);
        self.reader.abort_all();
        while self.reader.join_next().await.is_some() {}
    }

    pub(super) async fn cancel_and_retire(
        mut self,
    ) -> Result<(centeral_sdk::host_control::CleanupReason, Option<String>), String> {
        let result = tokio::time::timeout(Duration::from_secs(20), self.cleanup(true))
            .await
            .map_err(|_| "local host cleanup is still pending".to_string())
            .and_then(|result| result);
        self.retire().await;
        result
    }
}
