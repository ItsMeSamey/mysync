//! Versioned binary VPN packet lane on the existing authenticated IPC socket.
//! Control binding is JSON; packet payloads are never JSON encoded on this lane.
//! The lane does not open/close a session, own a TUN, or grant exit-node access.
#![forbid(unsafe_code)]

use crate::framing::{read_json, write_json};
use crate::protocol::{
    Envelope, Event, Request, Response, SessionOperationId, SessionStatus, SessionTransport,
    Target, validate_app_id,
};
use crate::vpn::{ExitDestinationPolicy, ExitNetwork, PROTOCOL, PacketDirection};
use crate::{Endpoint, Error, Handler, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;

#[path = "vpn_packet_incoming.rs"]
mod incoming;
pub use incoming::{
    IncomingVpnPacketAdmission, IncomingVpnPacketApproval, IncomingVpnPacketBinding,
};

pub const VERSION: u16 = 1;
pub const MAX_PACKETS: usize = 16;
pub const MAX_DATAGRAM_BYTES: usize = 9008;
pub const MAX_BATCH_BYTES: usize = 26 + MAX_PACKETS * (2 + MAX_DATAGRAM_BYTES);
pub const MAX_WAIT_MS: u16 = 100;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const EXCHANGE: u8 = 1;
const CLOSE: u8 = 2;
const CLOSED: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VpnPacketBinding {
    pub version: u16,
    pub account_public_key: String,
    pub operation: SessionOperationId,
    pub session_id: String,
    pub peer_account: String,
    pub peer_device: String,
    pub network: ExitNetwork,
    pub access: ExitDestinationPolicy,
    pub handshake_nonce: String,
    pub after_sequence: u64,
}

fn protocol(message: &str) -> Error {
    Error::Protocol(message.into())
}
fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
impl VpnPacketBinding {
    pub fn validate(&self) -> Result<()> {
        if self.version != VERSION
            || !hex(&self.account_public_key, 64)
            || !self.operation.is_valid()
            || !hex(&self.peer_account, 64)
            || !hex(&self.handshake_nonce, 32)
            || self.session_id.is_empty()
            || self.session_id.len() > 256
            || self.peer_device.is_empty()
            || self.peer_device.len() > 256
            || self.session_id.chars().any(char::is_control)
            || self.peer_device.chars().any(char::is_control)
        {
            return Err(protocol("invalid VPN packet-lane binding"));
        }
        self.network
            .validate_destination_policy(self.access)
            .map_err(|_| protocol("invalid VPN packet-lane network policy"))
    }
    pub fn validate_datagram(&self, bytes: &[u8], direction: PacketDirection) -> Result<()> {
        validate_datagram_policy(&self.network, self.access, bytes, direction)
    }
    fn duplicate_control(&self, bytes: &[u8]) -> Result<bool> {
        if !bytes.starts_with(b"CVPC\x01") {
            return Ok(false);
        }
        if bytes.len() > 2048 {
            return Err(protocol("VPN control exceeds limit"));
        }
        let value: serde_json::Value =
            serde_json::from_slice(&bytes[5..]).map_err(|_| protocol("invalid VPN control"))?;
        let Some(object) = value.as_object() else {
            return Err(protocol("invalid VPN control"));
        };
        if value.get("nonce").and_then(serde_json::Value::as_str)
            != Some(self.handshake_nonce.as_str())
        {
            return Err(protocol("VPN control nonce changed"));
        }
        match value.get("kind").and_then(serde_json::Value::as_str) {
            Some("established") if object.len() == 2 => Ok(true),
            Some("configured") if object.len() == 4 => {
                let network: ExitNetwork = serde_json::from_value(value["network"].clone())
                    .map_err(|_| protocol("invalid repeated VPN configuration"))?;
                let access: ExitDestinationPolicy = serde_json::from_value(value["access"].clone())
                    .map_err(|_| protocol("invalid repeated VPN access"))?;
                if network != self.network || access != self.access {
                    return Err(protocol("VPN configuration changed after establishment"));
                }
                Ok(true)
            }
            _ => Err(protocol("VPN handshake no longer established")),
        }
    }
}

fn validate_datagram_policy(
    network: &ExitNetwork,
    access: ExitDestinationPolicy,
    bytes: &[u8],
    direction: PacketDirection,
) -> Result<()> {
    if bytes.len() < 8
        || bytes.len() > 8 + usize::from(network.mtu)
        || &bytes[..6] != b"CVPN\x01\x00"
        || usize::from(u16::from_be_bytes([bytes[6], bytes[7]])) != bytes.len() - 8
    {
        return Err(protocol("invalid VPN packet-lane datagram"));
    }
    network
        .validate_packet_policy(&bytes[8..], direction, access)
        .map_err(|_| protocol("VPN packet is outside the negotiated policy"))
}

#[derive(Clone)]
pub(crate) enum LaneBinding {
    Client(VpnPacketBinding),
    Incoming(IncomingVpnPacketBinding),
}
impl From<VpnPacketBinding> for LaneBinding {
    fn from(value: VpnPacketBinding) -> Self {
        Self::Client(value)
    }
}
impl From<IncomingVpnPacketBinding> for LaneBinding {
    fn from(value: IncomingVpnPacketBinding) -> Self {
        Self::Incoming(value)
    }
}
impl LaneBinding {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Client(b) => b.validate(),
            Self::Incoming(b) => b.validate(),
        }
    }
    fn session_id(&self) -> &str {
        match self {
            Self::Client(b) => &b.session_id,
            Self::Incoming(b) => b.session_id(),
        }
    }
    fn cursor(&self) -> u64 {
        match self {
            Self::Client(b) => b.after_sequence,
            Self::Incoming(b) => b.after_sequence,
        }
    }
    fn outgoing(&self) -> PacketDirection {
        match self {
            Self::Client(_) => PacketDirection::FromClient,
            Self::Incoming(_) => PacketDirection::ToClient,
        }
    }
    fn incoming(&self) -> PacketDirection {
        match self {
            Self::Client(_) => PacketDirection::ToClient,
            Self::Incoming(_) => PacketDirection::FromClient,
        }
    }
    fn validate_datagram(&self, bytes: &[u8], direction: PacketDirection) -> Result<()> {
        match self {
            Self::Client(b) => b.validate_datagram(bytes, direction),
            Self::Incoming(b) => {
                validate_datagram_policy(&b.admission.approval.network, b.access, bytes, direction)
            }
        }
    }
    async fn duplicate_control<H: Handler>(
        &self,
        handler: &H,
        app: &str,
        bytes: &[u8],
    ) -> Result<bool> {
        match self {
            Self::Client(b) => b.duplicate_control(bytes),
            Self::Incoming(b) if bytes.starts_with(b"CVPC\x01") => {
                if bytes.len() > 2048 {
                    return Err(protocol("VPN control exceeds limit"));
                }
                handler
                    .vpn_incoming_packet_lane_control(app, b, bytes.to_vec())
                    .await?;
                Ok(true)
            }
            Self::Incoming(_) => Ok(false),
        }
    }
    async fn send<H: Handler>(&self, handler: &H, app: &str, bytes: Vec<u8>) -> Response {
        match self {
            Self::Client(b) => {
                handler
                    .vpn_packet_lane_send(app, &b.session_id, bytes)
                    .await
            }
            Self::Incoming(b) => handler.vpn_incoming_packet_lane_send(app, b, bytes).await,
        }
    }
}
async fn validate_owner<H: Handler>(handler: &H, app: &str, binding: &LaneBinding) -> Result<()> {
    match binding {
        LaneBinding::Client(b) => validate_client_owner(handler, app, b).await,
        LaneBinding::Incoming(b) => {
            handler.vpn_incoming_packet_lane_admission(app, b).await?;
            handler.vpn_packet_lane_admission(app, b.session_id()).await
        }
    }
}

/// Per-Provider-instance ownership. No endpoint token is stored in this registry.
#[derive(Default)]
pub(crate) struct LaneRegistry(Mutex<BTreeSet<(String, String)>>);
struct LaneLease {
    registry: Arc<LaneRegistry>,
    key: (String, String),
}
impl LaneRegistry {
    fn claim(self: &Arc<Self>, app: &str, session: &str) -> Result<LaneLease> {
        let key = (app.to_owned(), session.to_owned());
        let mut active = self
            .0
            .lock()
            .map_err(|_| protocol("VPN lane registry unavailable"))?;
        if active.len() >= 16 || !active.insert(key.clone()) {
            return Err(protocol(
                "VPN session already has a packet reader or lane limit reached",
            ));
        }
        Ok(LaneLease {
            registry: self.clone(),
            key,
        })
    }
}
impl Drop for LaneLease {
    fn drop(&mut self) {
        if let Ok(mut active) = self.registry.0.lock() {
            active.remove(&self.key);
        }
    }
}

async fn validate_client_owner<H: Handler>(
    handler: &H,
    app: &str,
    binding: &VpnPacketBinding,
) -> Result<()> {
    match handler.handle(app, Request::GetIdentity).await {
        Response::Identity { public_key, .. } if public_key == binding.account_public_key => {}
        _ => return Err(protocol("VPN Provider account changed")),
    }
    let session = match handler
        .handle(
            app,
            Request::GetSessionOperation {
                operation: binding.operation.clone(),
            },
        )
        .await
    {
        Response::SessionOperation(Some(session)) => session,
        _ => return Err(protocol("VPN operation is no longer admitted")),
    };
    let target_matches = match &session.target {
        Target::Device { device_id } => {
            binding.peer_account == binding.account_public_key && device_id == &binding.peer_device
        }
        Target::AccountDevice {
            public_key,
            device_id,
        } => public_key == &binding.peer_account && device_id == &binding.peer_device,
        _ => false,
    };
    if session.id != binding.session_id
        || session.owner_app != app
        || session.protocol != PROTOCOL
        || session.transport != SessionTransport::Datagram
        || session.status != SessionStatus::Open
        || !target_matches
    {
        return Err(protocol("VPN session binding changed"));
    }
    match handler
        .handle(
            app,
            Request::GetSessionPeer {
                session_id: binding.session_id.clone(),
            },
        )
        .await
    {
        Response::SessionPeer(peer)
            if peer.session_id == binding.session_id
                && peer.initiated_by_local
                && peer.account_public_key == binding.peer_account
                && peer.device_id == binding.peer_device =>
        {
            handler
                .vpn_packet_lane_admission(app, &binding.session_id)
                .await
        }
        _ => Err(protocol("VPN authenticated peer is no longer current")),
    }
}

#[derive(Debug)]
struct Frame {
    kind: u8,
    ticket: u64,
    cursor: u64,
    wait_ms: u16,
    packets: Vec<Vec<u8>>,
}
impl Frame {
    fn validate(&self) -> Result<()> {
        if !matches!(self.kind, EXCHANGE | CLOSE | CLOSED)
            || self.ticket == 0
            || self.wait_ms > MAX_WAIT_MS
            || self.packets.len() > MAX_PACKETS
            || (self.kind != EXCHANGE && (!self.packets.is_empty() || self.wait_ms != 0))
            || self
                .packets
                .iter()
                .any(|p| p.is_empty() || p.len() > MAX_DATAGRAM_BYTES)
        {
            return Err(protocol("invalid VPN binary batch"));
        }
        Ok(())
    }
}
async fn write_frame<W: AsyncWrite + Unpin>(stream: &mut W, frame: &Frame) -> Result<()> {
    frame.validate()?;
    let mut bytes = Vec::with_capacity(
        MAX_BATCH_BYTES.min(26 + frame.packets.iter().map(|p| p.len() + 2).sum::<usize>()),
    );
    bytes.extend_from_slice(b"CVPB\x01");
    bytes.push(frame.kind);
    bytes.extend_from_slice(&(frame.packets.len() as u16).to_be_bytes());
    bytes.extend_from_slice(&frame.ticket.to_be_bytes());
    bytes.extend_from_slice(&frame.cursor.to_be_bytes());
    bytes.extend_from_slice(&frame.wait_ms.to_be_bytes());
    for packet in &frame.packets {
        bytes.extend_from_slice(&(packet.len() as u16).to_be_bytes());
        bytes.extend_from_slice(packet);
    }
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}
async fn read_frame<R: AsyncRead + Unpin>(stream: &mut R) -> Result<Frame> {
    let mut header = [0u8; 26];
    stream.read_exact(&mut header).await?;
    if &header[..5] != b"CVPB\x01" {
        return Err(protocol("unsupported VPN binary batch version"));
    }
    let count = usize::from(u16::from_be_bytes([header[6], header[7]]));
    let mut frame = Frame {
        kind: header[5],
        ticket: u64::from_be_bytes([
            header[8], header[9], header[10], header[11], header[12], header[13], header[14],
            header[15],
        ]),
        cursor: u64::from_be_bytes([
            header[16], header[17], header[18], header[19], header[20], header[21], header[22],
            header[23],
        ]),
        wait_ms: u16::from_be_bytes([header[24], header[25]]),
        packets: Vec::new(),
    };
    frame.validate()?;
    if count > MAX_PACKETS || (frame.kind != EXCHANGE && count != 0) {
        return Err(protocol("VPN batch count exceeds limit"));
    }
    for _ in 0..count {
        let length = usize::from(stream.read_u16().await?);
        if length == 0 || length > MAX_DATAGRAM_BYTES {
            return Err(protocol("VPN packet length exceeds limit"));
        }
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await?;
        frame.packets.push(bytes);
    }
    Ok(frame)
}

/// Called only after existing endpoint-token/app validation. The handshake reply is
/// still JSON. After Applied, all packet bytes use the bounded binary framing above.
pub(crate) async fn serve<H: Handler, B: Into<LaneBinding>>(
    stream: TcpStream,
    handler: Arc<H>,
    app: String,
    binding: B,
    registry: Arc<LaneRegistry>,
    budget: Arc<Semaphore>,
) -> Result<()> {
    let binding = binding.into();
    let lifetime = matches!(&binding, LaneBinding::Incoming(_)).then(|| Arc::new(()));
    let witness = lifetime.as_ref().map(Arc::downgrade);
    // The inner future owns the socket and lease, including on cancellation.
    let result = serve_owned(stream, handler, app, binding, registry, budget, witness).await;
    drop(lifetime);
    result
}
async fn serve_owned<H: Handler>(
    mut stream: TcpStream,
    handler: Arc<H>,
    app: String,
    binding: LaneBinding,
    registry: Arc<LaneRegistry>,
    budget: Arc<Semaphore>,
    witness: Option<std::sync::Weak<()>>,
) -> Result<()> {
    let admission = async {
        binding.validate()?;
        let lease = registry.claim(&app, binding.session_id())?;
        if let (LaneBinding::Incoming(binding), Some(witness)) = (&binding, witness) {
            handler
                .observe_incoming_lane_lifetime(&app, binding, witness)
                .await?;
        }
        let permit = budget
            .acquire_many_owned((MAX_BATCH_BYTES * 2) as u32)
            .await
            .map_err(|_| protocol("VPN lane byte budget closed"))?;
        validate_owner(handler.as_ref(), &app, &binding).await?;
        Ok::<_, Error>((lease, permit))
    };
    let admitted = tokio::time::timeout(IO_TIMEOUT, admission).await;
    let (_lease, _permit) = match admitted {
        Ok(Ok(owned)) => owned,
        _ => {
            let response = Response::Error {
                code: "vpn_lane_rejected".into(),
                message: "VPN lane binding or admission is unavailable".into(),
            };
            tokio::time::timeout(IO_TIMEOUT, write_json(&mut stream, &response))
                .await
                .map_err(|_| protocol("VPN lane rejection timed out"))??;
            return Err(protocol("VPN lane binding or admission is unavailable"));
        }
    };
    tokio::time::timeout(IO_TIMEOUT, write_json(&mut stream, &Response::Applied))
        .await
        .map_err(|_| protocol("VPN lane handshake timed out"))??;
    let mut ticket = 1u64;
    let mut cursor = binding.cursor();
    loop {
        let frame = tokio::time::timeout(IDLE_TIMEOUT, read_frame(&mut stream))
            .await
            .map_err(|_| protocol("VPN lane idle timeout"))??;
        if frame.ticket != ticket || frame.cursor != cursor {
            return Err(protocol("VPN lane sequence mismatch"));
        }
        if frame.kind == CLOSE {
            let reply = Frame {
                kind: CLOSED,
                ticket,
                cursor,
                wait_ms: 0,
                packets: Vec::new(),
            };
            tokio::time::timeout(IO_TIMEOUT, write_frame(&mut stream, &reply))
                .await
                .map_err(|_| protocol("VPN lane close acknowledgement timed out"))??;
            stream.shutdown().await?;
            return Ok(());
        }
        if frame.kind != EXCHANGE {
            return Err(protocol("unexpected VPN lane frame"));
        }
        let exchange = async {
            validate_owner(handler.as_ref(), &app, &binding).await?;
            // Validate the WHOLE batch before sending its first packet.
            for packet in &frame.packets {
                binding.validate_datagram(packet, binding.outgoing())?;
            }
            for packet in frame.packets {
                if !matches!(
                    binding.send(handler.as_ref(), &app, packet).await,
                    Response::Applied
                ) {
                    // A prefix may have been delivered. This connection closes and is never replayed.
                    return Err(protocol(
                        "VPN datagram delivery failed; batch outcome may be partial",
                    ));
                }
            }
            let events = match handler
                .handle(
                    &app,
                    Request::WaitEvents {
                        after_sequence: cursor,
                        limit: MAX_PACKETS as u32,
                        timeout_ms: u64::from(frame.wait_ms),
                    },
                )
                .await
            {
                Response::Events(events) if events.len() <= MAX_PACKETS => events,
                _ => return Err(protocol("VPN event batch unavailable")),
            };
            let mut packets = Vec::new();
            for record in events {
                if record.sequence <= cursor {
                    return Err(protocol("VPN event sequence did not advance"));
                }
                cursor = record.sequence;
                match record.event {
                    Event::SessionDatagram {
                        session_id,
                        payload,
                    } if session_id == binding.session_id() => {
                        if binding
                            .duplicate_control(handler.as_ref(), &app, &payload)
                            .await?
                        {
                            continue;
                        }
                        binding.validate_datagram(&payload, binding.incoming())?;
                        packets.push(payload);
                    }
                    Event::SessionChanged(session)
                        if session.id == binding.session_id()
                            && session.status != SessionStatus::Open =>
                    {
                        return Err(protocol("VPN session closed"));
                    }
                    Event::SessionData { session_id, .. } if session_id == binding.session_id() => {
                        return Err(protocol("VPN session transport changed"));
                    }
                    _ => {}
                }
            }
            // Revalidate after the wait, even if no data arrived: revocation is not packet-driven.
            validate_owner(handler.as_ref(), &app, &binding).await?;
            Ok::<_, Error>(Frame {
                kind: EXCHANGE,
                ticket,
                cursor,
                wait_ms: 0,
                packets,
            })
        };
        let response = tokio::time::timeout(IO_TIMEOUT, exchange)
            .await
            .map_err(|_| protocol("VPN exchange timed out; delivery may be partial"))??;
        tokio::time::timeout(IO_TIMEOUT, write_frame(&mut stream, &response))
            .await
            .map_err(|_| protocol("VPN batch response timed out"))??;
        ticket = ticket
            .checked_add(1)
            .ok_or_else(|| protocol("VPN lane sequence exhausted"))?;
    }
}

/// Single owner, no internal spawned tasks and no automatic reconnect/replay.
/// Cancellation is allowed only when permanently abandoning/closing this lane.
pub struct VpnPacketLane {
    stream: TcpStream,
    binding: LaneBinding,
    ticket: u64,
    cursor: u64,
    poisoned: bool,
}
impl VpnPacketLane {
    pub async fn connect(
        endpoint: Endpoint,
        app: String,
        binding: VpnPacketBinding,
    ) -> Result<Self> {
        Self::connect_bound(endpoint, app, LaneBinding::Client(binding)).await
    }
    pub async fn connect_incoming(
        endpoint: Endpoint,
        app: String,
        binding: IncomingVpnPacketBinding,
    ) -> Result<Self> {
        Self::connect_bound(endpoint, app, LaneBinding::Incoming(binding)).await
    }
    async fn connect_bound(endpoint: Endpoint, app: String, binding: LaneBinding) -> Result<Self> {
        binding.validate()?;
        if !validate_app_id(&app) || endpoint.port == 0 || !hex(&endpoint.token, 64) {
            return Err(protocol("invalid pinned VPN endpoint"));
        }
        let operation = async {
            let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port)).await?;
            stream.set_nodelay(true)?;
            let cursor = binding.cursor();
            let request = match &binding {
                LaneBinding::Client(binding) => Request::BindVpnPacketLane {
                    binding: binding.clone(),
                },
                LaneBinding::Incoming(binding) => Request::BindIncomingVpnPacketLane {
                    binding: binding.clone(),
                },
            };
            write_json(
                &mut stream,
                &Envelope {
                    token: endpoint.token,
                    app_id: app,
                    request,
                },
            )
            .await?;
            if !matches!(
                read_json::<_, Response>(&mut stream).await?,
                Response::Applied
            ) {
                return Err(protocol("Provider did not admit VPN binary lane version 1"));
            }
            Ok(Self {
                stream,
                binding,
                ticket: 1,
                cursor,
                poisoned: false,
            })
        };
        tokio::time::timeout(IO_TIMEOUT, operation)
            .await
            .map_err(|_| protocol("VPN lane attach timed out"))?
    }
    pub async fn exchange(&mut self, packets: Vec<Vec<u8>>, wait_ms: u16) -> Result<Vec<Vec<u8>>> {
        if self.poisoned {
            return Err(protocol("VPN lane is closed or has an uncertain exchange"));
        }
        let frame = Frame {
            kind: EXCHANGE,
            ticket: self.ticket,
            cursor: self.cursor,
            wait_ms,
            packets,
        };
        frame.validate()?;
        for packet in &frame.packets {
            self.binding
                .validate_datagram(packet, self.binding.outgoing())?;
        }
        // Set before any I/O: cancellation or any failure prevents later replay on this socket.
        self.poisoned = true;
        let operation = async {
            write_frame(&mut self.stream, &frame).await?;
            let reply = read_frame(&mut self.stream).await?;
            if reply.kind != EXCHANGE
                || reply.ticket != self.ticket
                || reply.cursor < self.cursor
                || reply.wait_ms != 0
            {
                return Err(protocol("VPN binary reply binding mismatch"));
            }
            for packet in &reply.packets {
                self.binding
                    .validate_datagram(packet, self.binding.incoming())?;
            }
            self.ticket = self
                .ticket
                .checked_add(1)
                .ok_or_else(|| protocol("VPN lane sequence exhausted"))?;
            self.cursor = reply.cursor;
            Ok(reply.packets)
        };
        let packets = tokio::time::timeout(IO_TIMEOUT, operation)
            .await
            .map_err(|_| protocol("VPN binary exchange timed out; outcome unknown"))??;
        self.poisoned = false;
        Ok(packets)
    }
    pub async fn close(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(protocol(
                "VPN lane closure cannot be acknowledged after an uncertain exchange",
            ));
        }
        self.poisoned = true;
        let operation = async {
            write_frame(
                &mut self.stream,
                &Frame {
                    kind: CLOSE,
                    ticket: self.ticket,
                    cursor: self.cursor,
                    wait_ms: 0,
                    packets: Vec::new(),
                },
            )
            .await?;
            let reply = read_frame(&mut self.stream).await?;
            if reply.kind != CLOSED || reply.ticket != self.ticket || reply.cursor != self.cursor {
                return Err(protocol("VPN lane close acknowledgement mismatch"));
            }
            let mut extra = [0; 1];
            if self.stream.read(&mut extra).await? != 0 {
                return Err(protocol("VPN lane sent data after closure"));
            }
            self.stream.shutdown().await?;
            Ok(())
        };
        tokio::time::timeout(IO_TIMEOUT, operation)
            .await
            .map_err(|_| protocol("VPN lane close timed out"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    pub(super) fn binding() -> VpnPacketBinding {
        VpnPacketBinding {
            version: 1,
            account_public_key: "11".repeat(32),
            operation: SessionOperationId {
                namespace: "22".repeat(16),
                sequence: 1,
            },
            session_id: "owned-session".into(),
            peer_account: "33".repeat(32),
            peer_device: "device".into(),
            network: ExitNetwork {
                mtu: 1280,
                ipv4: Ipv4Addr::new(10, 4, 0, 2),
                ipv6: None,
                dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
                dns_service: None,
            },
            access: ExitDestinationPolicy::InternetOnly,
            handshake_nonce: "44".repeat(16),
            after_sequence: 10,
        }
    }
    #[tokio::test]
    async fn fragmented_binary_batch_preserves_all_bytes_and_boundaries() {
        let expected = vec![vec![0, 255, 1, 128], vec![7; 9008]];
        let frame = Frame {
            kind: EXCHANGE,
            ticket: 9,
            cursor: 42,
            wait_ms: 100,
            packets: expected.clone(),
        };
        let (mut a, mut b) = tokio::io::duplex(3);
        let (sent, received) = tokio::join!(write_frame(&mut a, &frame), read_frame(&mut b));
        sent.unwrap();
        let actual = received.unwrap();
        assert_eq!(actual.packets, expected);
        assert_eq!(actual.ticket, 9);
        assert_eq!(actual.cursor, 42);
    }
    #[tokio::test]
    async fn oversized_count_and_packet_are_rejected_before_body_allocation() {
        let mut header = b"CVPB\x01\x01".to_vec();
        header.extend_from_slice(&17u16.to_be_bytes());
        header.extend_from_slice(&1u64.to_be_bytes());
        header.extend_from_slice(&0u64.to_be_bytes());
        header.extend_from_slice(&0u16.to_be_bytes());
        assert!(read_frame(&mut header.as_slice()).await.is_err());
        header[6..8].copy_from_slice(&1u16.to_be_bytes());
        header.extend_from_slice(&9009u16.to_be_bytes());
        assert!(read_frame(&mut header.as_slice()).await.is_err());
    }
    #[tokio::test]
    async fn truncated_body_is_not_an_empty_success() {
        let frame = Frame {
            kind: EXCHANGE,
            ticket: 1,
            cursor: 0,
            wait_ms: 0,
            packets: vec![vec![1, 2, 3]],
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).await.unwrap();
        bytes.pop();
        assert!(read_frame(&mut bytes.as_slice()).await.is_err());
    }
    #[test]
    fn exact_duplicate_control_is_allowed_but_reconfiguration_is_not() {
        let binding = binding();
        let mut value = serde_json::json!({"kind":"configured","nonce":binding.handshake_nonce,"network":binding.network,"access":binding.access});
        let encode = |v: &serde_json::Value| {
            let mut b = b"CVPC\x01".to_vec();
            b.extend(serde_json::to_vec(v).unwrap());
            b
        };
        assert!(binding.duplicate_control(&encode(&value)).unwrap());
        value["network"]["mtu"] = 1290.into();
        assert!(binding.duplicate_control(&encode(&value)).is_err());
        value = serde_json::json!({"kind":"established","nonce":"55".repeat(16)});
        assert!(binding.duplicate_control(&encode(&value)).is_err());
    }
    #[test]
    fn reader_claim_is_exclusive_until_actual_owner_drop() {
        let registry = Arc::new(LaneRegistry::default());
        let claim = registry.claim("app", "session").unwrap();
        assert!(registry.claim("app", "session").is_err());
        drop(claim);
        assert!(registry.claim("app", "session").is_ok());
    }
    #[test]
    fn invalid_version_operation_and_network_fail_before_connect() {
        let mut b = binding();
        b.version = 2;
        assert!(b.validate().is_err());
        b.version = 1;
        b.operation.sequence = 0;
        assert!(b.validate().is_err());
        b.operation.sequence = 1;
        b.network.mtu = 1279;
        assert!(b.validate().is_err());
    }
}

#[cfg(test)]
#[path = "vpn_packet_lane_integration_tests.rs"]
mod integration_tests;
