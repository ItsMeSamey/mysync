//! One retained loopback UDP/TCP listener. The helper owns sockets until DNS reversion.
use super::dns_codec::{MAX_MESSAGE, NameAnswer, NameTarget, Question};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
const CLIENTS: usize = 16;
const IO: Duration = Duration::from_secs(2);
pub(crate) struct Reply {
    answer: NameAnswer,
    live: Option<Arc<std::sync::atomic::AtomicBool>>,
}
impl Reply {
    pub(crate) fn new(
        answer: NameAnswer,
        live: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Self {
        Self { answer, live }
    }
    pub(crate) fn checked(&self) -> NameAnswer {
        if matches!(self.answer, NameAnswer::Address(_))
            && !self
                .live
                .as_ref()
                .is_some_and(|gate| gate.load(std::sync::atomic::Ordering::Acquire))
        {
            NameAnswer::Unavailable
        } else {
            self.answer
        }
    }
}
pub(crate) struct Query {
    pub target: NameTarget,
    pub answer: oneshot::Sender<Reply>,
}
#[must_use]
pub(crate) struct Server {
    endpoint: SocketAddrV4,
    // Retain these even after the worker ends, until resolver cleanup is confirmed.
    _udp: Arc<UdpSocket>,
    _tcp: Arc<TcpListener>,
    stop: watch::Sender<bool>,
    refused: watch::Sender<bool>,
    handle: Option<JoinHandle<io::Result<()>>>,
    joined: Option<std::result::Result<(), String>>,
    requests: mpsc::Receiver<Query>,
}
impl Server {
    /// No task/socket can escape before the complete original owner is returned.
    pub(crate) fn bind(account: [u8; 32]) -> io::Result<Self> {
        let mut pair = None;
        for _ in 0..8 {
            let tcp = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let SocketAddr::V4(endpoint) = tcp.local_addr()? else {
                unreachable!()
            };
            if endpoint.port() < 1024 {
                continue;
            }
            match std::net::UdpSocket::bind(endpoint) {
                Ok(udp) => {
                    pair = Some((endpoint, tcp, udp));
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => continue,
                Err(error) => return Err(error),
            }
        }
        let (endpoint, tcp, udp) = pair.ok_or_else(|| {
            io::Error::new(io::ErrorKind::AddrInUse, "no exclusive local DNS port")
        })?;
        tcp.set_nonblocking(true)?;
        udp.set_nonblocking(true)?;
        let tcp = Arc::new(TcpListener::from_std(tcp)?);
        let udp = Arc::new(UdpSocket::from_std(udp)?);
        let (stop, receiver) = watch::channel(false);
        let (send, requests) = mpsc::channel(CLIENTS);
        let (refused, refusal) = watch::channel(false);
        let handle = tokio::spawn(run(
            account,
            udp.clone(),
            tcp.clone(),
            receiver,
            refusal,
            send,
        ));
        Ok(Self {
            endpoint,
            _udp: udp,
            _tcp: tcp,
            stop,
            refused,
            handle: Some(handle),
            joined: None,
            requests,
        })
    }
    pub(crate) fn endpoint(&self) -> SocketAddrV4 {
        self.endpoint
    }
    pub(crate) fn refuse(&self) {
        self.refused.send_replace(true);
    }
    pub(crate) fn stop(&self) {
        self.refuse();
        self.stop.send_replace(true);
    }
    pub(crate) async fn next(&mut self) -> Option<Query> {
        self.requests.recv().await
    }
    pub(crate) async fn join(&mut self) -> std::result::Result<(), String> {
        self.stop();
        if let Some(handle) = self.handle.as_mut() {
            self.joined = Some(match handle.await {
                Ok(result) => result.map_err(|e| e.to_string()),
                Err(error) => Err(error.to_string()),
            });
            self.handle.take();
        }
        self.joined
            .clone()
            .unwrap_or_else(|| Err("original DNS task absent".into()))
    }
}
async fn answer(
    question: &Question,
    send: &mpsc::Sender<Query>,
    mut refused: watch::Receiver<bool>,
) -> Reply {
    if *refused.borrow() {
        return Reply::new(NameAnswer::Unavailable, None);
    }
    let Some(target) = question.target() else {
        return Reply::new(NameAnswer::NotFound, None);
    };
    let (reply, result) = oneshot::channel();
    if send
        .try_send(Query {
            target,
            answer: reply,
        })
        .is_err()
    {
        return Reply::new(NameAnswer::Unavailable, None);
    }
    tokio::select! {
        biased;
        _=refused.changed()=>Reply::new(NameAnswer::Unavailable,None),
        reply=result=>reply.unwrap_or_else(|_|Reply::new(NameAnswer::Unavailable,None)),
    }
}
async fn tcp_query(
    mut socket: TcpStream,
    account: [u8; 32],
    send: mpsc::Sender<Query>,
    refused: watch::Receiver<bool>,
) {
    let _ = timeout(IO, async {
        let length = usize::from(socket.read_u16().await?);
        if !(12..=MAX_MESSAGE).contains(&length) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "DNS frame bound",
            ));
        }
        let mut bytes = vec![0; length];
        socket.read_exact(&mut bytes).await?;
        let question = Question::parse(&bytes, &account)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "DNS question"))?;
        let response = question.response(answer(&question, &send, refused).await.checked());
        socket.write_u16(response.len() as u16).await?;
        socket.write_all(&response).await?;
        socket.shutdown().await
    })
    .await;
}
async fn run(
    account: [u8; 32],
    udp: Arc<UdpSocket>,
    tcp: Arc<TcpListener>,
    mut stop: watch::Receiver<bool>,
    refused: watch::Receiver<bool>,
    send: mpsc::Sender<Query>,
) -> io::Result<()> {
    let mut jobs = JoinSet::new();
    let mut bytes = [0u8; MAX_MESSAGE + 1];
    let mut failure = None;
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            _=stop.changed()=>break,
            done=jobs.join_next(),if !jobs.is_empty()=>{
                if let Some(Err(error))=done {failure=Some(io::Error::other(error));break;}
            },
            result=tcp.accept(),if jobs.len()<CLIENTS=>match result {
                Ok((socket,address)) if address.ip().is_loopback()=>{
                    let send=send.clone();let mut closed=stop.clone();let refusal=refused.clone();
                    jobs.spawn(async move {tokio::select! { _=closed.changed()=>{},_=tcp_query(socket,account,send,refusal)=>{} }});
                },
                Ok(_)=>{},Err(error)=>{failure=Some(error);break;}
            },
            result=udp.recv_from(&mut bytes),if jobs.len()<CLIENTS=>match result {
                Ok((size,address)) if address.ip().is_loopback()=>{
                    if let Some(question)=Question::parse(&bytes[..size],&account) {
                        let send=send.clone();let socket=udp.clone();let mut closed=stop.clone();let refusal=refused.clone();
                        jobs.spawn(async move {tokio::select! {
                            _=closed.changed()=>{},
                            _=timeout(IO,async {let response=question.response(answer(&question,&send,refusal).await.checked());let _=socket.send_to(&response,address).await;})=>{}
                        }});
                    }
                },
                Ok(_)=>{},Err(error)=>{failure=Some(error);break;}
            }
        }
    }
    // Every admitted local client has its own finite IO deadline. Never detach/abort it.
    drop(send);
    while let Some(done) = jobs.join_next().await {
        if let Err(error) = done {
            failure.get_or_insert(io::Error::other(error));
        }
    }
    failure.map_or(Ok(()), Err)
}
