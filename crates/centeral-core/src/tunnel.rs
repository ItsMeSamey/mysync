use crate::acl::{AccessControl, Capability, Resource};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UdpSocket};

const MAX_UDP_PAYLOAD: usize = 65_507;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Tcp,
    Udp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelRequest {
    pub service: String,
    pub transport: Transport,
    pub host: String,
    pub port: u16,
}

impl TunnelRequest {
    pub fn new(
        service: impl Into<String>,
        transport: Transport,
        host: impl Into<String>,
        port: u16,
    ) -> Result<Self> {
        let request = Self {
            service: service.into(),
            transport,
            host: host.into(),
            port,
        };
        if request.service.is_empty() || request.host.is_empty() || request.port == 0 {
            return Err(Error::InvalidInput(
                "tunnel service, host and non-zero port are required".into(),
            ));
        }
        Ok(request)
    }

    pub fn authorize(&self, acl: &AccessControl, subject: &[u8; 32], now_ms: u64) -> Result<()> {
        let resource = Resource::Tunnel(self.service.clone());
        if acl.check(subject, &resource, Capability::OpenTunnel, now_ms) {
            Ok(())
        } else {
            Err(Error::PermissionDenied(format!(
                "no tunnel access to {}",
                self.service
            )))
        }
    }
}

/// Bridges a Noise/UDX stream to a TCP service after authorization.
pub async fn serve_tcp<S>(
    request: &TunnelRequest,
    acl: &AccessControl,
    subject: &[u8; 32],
    now_ms: u64,
    stream: &mut S,
) -> Result<(u64, u64)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    request.authorize(acl, subject, now_ms)?;
    if request.transport != Transport::Tcp {
        return Err(Error::InvalidInput(
            "serve_tcp requires TCP transport".into(),
        ));
    }
    let mut target = TcpStream::connect((request.host.as_str(), request.port)).await?;
    Ok(tokio::io::copy_bidirectional(stream, &mut target).await?)
}

/// Relays framed datagrams between an encrypted UDX stream and a UDP service.
/// Each stream frame contains one [`Datagram`], preserving message boundaries.
pub async fn serve_udp<S>(
    request: &TunnelRequest,
    acl: &AccessControl,
    subject: &[u8; 32],
    now_ms: u64,
    stream: S,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    request.authorize(acl, subject, now_ms)?;
    if request.transport != Transport::Udp {
        return Err(Error::InvalidInput(
            "serve_udp requires UDP transport".into(),
        ));
    }
    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    socket
        .connect((request.host.as_str(), request.port))
        .await?;
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut buffer = vec![0u8; MAX_UDP_PAYLOAD];
    loop {
        tokio::select! {
            frame = crate::protocol::read_frame(&mut reader) => {
                let datagram = Datagram::decode(&frame?)?;
                let sent = socket.send(&datagram.0).await?;
                if sent != datagram.0.len() {
                    return Err(Error::Protocol(
                        "UDP socket performed a partial datagram send".into(),
                    ));
                }
            }
            result = socket.recv(&mut buffer) => {
                let length = result?;
                let encoded = Datagram(buffer[..length].to_vec()).encode()?;
                crate::protocol::write_frame(&mut writer, &encoded).await?;
            }
        }
    }
}

/// A datagram carried over the encrypted UDX stream. UDX supplies the underlying
/// UDP transport while this header preserves application datagram boundaries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Datagram(pub Vec<u8>);

impl Datagram {
    pub fn encode(&self) -> Result<Vec<u8>> {
        if self.0.len() > MAX_UDP_PAYLOAD {
            return Err(Error::InvalidInput(
                "UDP datagram exceeds 65507 bytes".into(),
            ));
        }
        let mut bytes = Vec::with_capacity(self.0.len() + 2);
        bytes.extend_from_slice(&(self.0.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&self.0);
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 2 {
            return Err(Error::Protocol("truncated datagram".into()));
        }
        let length = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
        if length > MAX_UDP_PAYLOAD {
            return Err(Error::Protocol("UDP datagram exceeds 65507 bytes".into()));
        }
        if bytes.len() != length + 2 {
            return Err(Error::Protocol("invalid datagram length".into()));
        }
        Ok(Self(bytes[2..].to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Identity;
    use crate::acl::{Grant, Resource};

    #[test]
    fn tunnel_requires_explicit_capability() {
        let owner = Identity::from_seed([1; 32]);
        let user = Identity::from_seed([2; 32]);
        let resource = Resource::Tunnel("ssh".into());
        let mut acl = AccessControl::default();
        acl.register(resource.clone(), owner.public_key()).unwrap();
        let request = TunnelRequest::new("ssh", Transport::Tcp, "127.0.0.1", 22).unwrap();
        assert!(request.authorize(&acl, &user.public_key(), 1).is_err());
        acl.apply(
            Grant::issue(
                &owner,
                user.public_key(),
                resource,
                [Capability::OpenTunnel],
                0,
                None,
            )
            .unwrap(),
            1,
        )
        .unwrap();
        request.authorize(&acl, &user.public_key(), 1).unwrap();
    }

    #[test]
    fn oversized_encoded_datagram_is_rejected() {
        let length = MAX_UDP_PAYLOAD + 1;
        let mut bytes = Vec::with_capacity(length + 2);
        bytes.extend_from_slice(&(length as u16).to_be_bytes());
        bytes.resize(length + 2, 0);
        assert!(Datagram::decode(&bytes).is_err());
    }

    #[test]
    fn datagram_boundaries_round_trip() {
        let datagram = Datagram(vec![0, 1, 2, 255]);
        assert_eq!(
            Datagram::decode(&datagram.encode().unwrap()).unwrap(),
            datagram
        );
    }

    fn tunnel_acl(transport: Transport) -> (AccessControl, Identity, Identity, TunnelRequest) {
        let owner = Identity::from_seed([1; 32]);
        let user = Identity::from_seed([2; 32]);
        let resource = Resource::Tunnel("echo".into());
        let mut acl = AccessControl::default();
        acl.register(resource.clone(), owner.public_key()).unwrap();
        acl.apply(
            Grant::issue(
                &owner,
                user.public_key(),
                resource,
                [Capability::OpenTunnel],
                0,
                None,
            )
            .unwrap(),
            1,
        )
        .unwrap();
        let request = TunnelRequest::new("echo", transport, "127.0.0.1", 1).unwrap();
        (acl, owner, user, request)
    }

    #[tokio::test]
    async fn tcp_bridge_moves_bytes_in_both_directions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4];
            socket.read_exact(&mut bytes).await.unwrap();
            socket.write_all(&bytes).await.unwrap();
        });
        let (acl, _, user, mut request) = tunnel_acl(Transport::Tcp);
        request.port = address.port();
        let (mut client, mut server) = tokio::io::duplex(64);
        let subject = user.public_key();
        let relay =
            tokio::spawn(async move { serve_tcp(&request, &acl, &subject, 1, &mut server).await });
        client.write_all(b"ping").await.unwrap();
        let mut response = [0; 4];
        client.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"ping");
        drop(client);
        relay.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn udp_bridge_preserves_datagrams() {
        let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = echo.local_addr().unwrap();
        tokio::spawn(async move {
            let mut bytes = [0; 64];
            let (length, peer) = echo.recv_from(&mut bytes).await.unwrap();
            echo.send_to(&bytes[..length], peer).await.unwrap();
        });
        let (acl, _, user, mut request) = tunnel_acl(Transport::Udp);
        request.port = address.port();
        let (mut client, server) = tokio::io::duplex(128);
        let subject = user.public_key();
        let relay =
            tokio::spawn(async move { serve_udp(&request, &acl, &subject, 1, server).await });
        let encoded = Datagram(b"one packet".to_vec()).encode().unwrap();
        crate::protocol::write_frame(&mut client, &encoded)
            .await
            .unwrap();
        let response = crate::protocol::read_frame(&mut client).await.unwrap();
        assert_eq!(
            Datagram::decode(&response).unwrap(),
            Datagram(b"one packet".to_vec())
        );
        relay.abort();
    }
}
