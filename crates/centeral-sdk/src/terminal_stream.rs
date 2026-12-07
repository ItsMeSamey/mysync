//! Framed input and output for an explicitly advertised PTY session.
//!
//! This protocol runs inside the existing owned, authenticated forward. It is
//! never auto-detected on a legacy raw shell stream. Keep each frame future
//! through completion, or permanently close the stream before cancelling it.

use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL: &str = "centeral.pty.v1";
pub const VERSION: u16 = 1;
pub const MAX_DATA_BYTES: usize = 64 * 1024;
pub const MAX_ERROR_BYTES: usize = 1024;
pub const MAX_DIMENSION: u16 = 4096;
const MAX_FRAME_BODY_BYTES: usize = MAX_DATA_BYTES + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalSize {
    pub columns: u16,
    pub rows: u16,
}

impl TerminalSize {
    pub fn validate(self) -> io::Result<Self> {
        if self.columns == 0
            || self.rows == 0
            || self.columns > MAX_DIMENSION
            || self.rows > MAX_DIMENSION
        {
            return Err(invalid(
                "terminal dimensions are outside the supported range",
            ));
        }
        Ok(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientFrame {
    Hello {
        version: u16,
        size: TerminalSize,
    },
    Input(Vec<u8>),
    Resize(TerminalSize),
    /// Send one configured canonical EOF-key event. This does not close input:
    /// pending input may be delivered instead of ending the shell. Raw terminals
    /// and platforms without a canonical EOF key can reject this event.
    EndInput,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerFrame {
    Ready { version: u16, size: TerminalSize },
    Output(Vec<u8>),
    Exited { code: Option<i32> },
    Error { message: String },
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn version_and_size(version: u16, size: TerminalSize) -> io::Result<Vec<u8>> {
    if version != VERSION {
        return Err(invalid("unsupported terminal stream version"));
    }
    let size = size.validate()?;
    let mut value = Vec::with_capacity(6);
    value.extend_from_slice(&version.to_be_bytes());
    value.extend_from_slice(&size.columns.to_be_bytes());
    value.extend_from_slice(&size.rows.to_be_bytes());
    Ok(value)
}

fn decode_size(value: &[u8]) -> io::Result<TerminalSize> {
    if value.len() != 4 {
        return Err(invalid("invalid terminal dimensions frame"));
    }
    TerminalSize {
        columns: u16::from_be_bytes([value[0], value[1]]),
        rows: u16::from_be_bytes([value[2], value[3]]),
    }
    .validate()
}

fn decode_hello(value: &[u8]) -> io::Result<(u16, TerminalSize)> {
    if value.len() != 6 {
        return Err(invalid("invalid terminal negotiation frame"));
    }
    let version = u16::from_be_bytes([value[0], value[1]]);
    if version != VERSION {
        return Err(invalid("unsupported terminal stream version"));
    }
    Ok((version, decode_size(&value[2..])?))
}

fn data_frame(tag: u8, data: &[u8]) -> io::Result<Vec<u8>> {
    if data.is_empty() || data.len() > MAX_DATA_BYTES {
        return Err(invalid("terminal data frame is empty or exceeds its bound"));
    }
    let mut value = Vec::with_capacity(data.len() + 1);
    value.push(tag);
    value.extend_from_slice(data);
    Ok(value)
}

fn client_body(frame: &ClientFrame) -> io::Result<Vec<u8>> {
    match frame {
        ClientFrame::Hello { version, size } => {
            let mut value = vec![1];
            value.extend(version_and_size(*version, *size)?);
            Ok(value)
        }
        ClientFrame::Input(data) => data_frame(2, data),
        ClientFrame::Resize(size) => {
            let size = size.validate()?;
            let mut value = vec![3];
            value.extend_from_slice(&size.columns.to_be_bytes());
            value.extend_from_slice(&size.rows.to_be_bytes());
            Ok(value)
        }
        ClientFrame::EndInput => Ok(vec![4]),
    }
}

fn server_body(frame: &ServerFrame) -> io::Result<Vec<u8>> {
    match frame {
        ServerFrame::Ready { version, size } => {
            let mut value = vec![0x81];
            value.extend(version_and_size(*version, *size)?);
            Ok(value)
        }
        ServerFrame::Output(data) => data_frame(0x82, data),
        ServerFrame::Exited { code } => {
            let mut value = vec![0x83, u8::from(code.is_some())];
            if let Some(code) = code {
                value.extend_from_slice(&code.to_be_bytes());
            }
            Ok(value)
        }
        ServerFrame::Error { message } => {
            if message.is_empty() || message.len() > MAX_ERROR_BYTES {
                return Err(invalid("terminal error is empty or exceeds its bound"));
            }
            let mut value = vec![0x84];
            value.extend_from_slice(message.as_bytes());
            Ok(value)
        }
    }
}

fn decode_client(value: Vec<u8>) -> io::Result<ClientFrame> {
    let (&tag, body) = value
        .split_first()
        .ok_or_else(|| invalid("empty terminal frame"))?;
    match tag {
        1 => {
            let (version, size) = decode_hello(body)?;
            Ok(ClientFrame::Hello { version, size })
        }
        2 if !body.is_empty() => Ok(ClientFrame::Input(body.to_vec())),
        3 => decode_size(body).map(ClientFrame::Resize),
        4 if body.is_empty() => Ok(ClientFrame::EndInput),
        _ => Err(invalid("invalid client terminal frame")),
    }
}

fn decode_server(value: Vec<u8>) -> io::Result<ServerFrame> {
    let (&tag, body) = value
        .split_first()
        .ok_or_else(|| invalid("empty terminal frame"))?;
    match tag {
        0x81 => {
            let (version, size) = decode_hello(body)?;
            Ok(ServerFrame::Ready { version, size })
        }
        0x82 if !body.is_empty() => Ok(ServerFrame::Output(body.to_vec())),
        0x83 => match body {
            [0] => Ok(ServerFrame::Exited { code: None }),
            [1, a, b, c, d] => Ok(ServerFrame::Exited {
                code: Some(i32::from_be_bytes([*a, *b, *c, *d])),
            }),
            _ => Err(invalid("invalid terminal exit status")),
        },
        0x84 if !body.is_empty() && body.len() <= MAX_ERROR_BYTES => {
            String::from_utf8(body.to_vec())
                .map(|message| ServerFrame::Error { message })
                .map_err(|_| invalid("terminal error is not UTF-8"))
        }
        _ => Err(invalid("invalid server terminal frame")),
    }
}

async fn read_body<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut prefix = [0; 4];
    if reader.read(&mut prefix[..1]).await? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut prefix[1..]).await?;
    let length = u32::from_be_bytes(prefix) as usize;
    if length == 0 || length > MAX_FRAME_BODY_BYTES {
        return Err(invalid("terminal frame length is outside its bound"));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

async fn write_body<W: AsyncWrite + Unpin>(writer: &mut W, body: Vec<u8>) -> io::Result<()> {
    let length = u32::try_from(body.len()).map_err(|_| invalid("terminal frame is too large"))?;
    writer.write_all(&length.to_be_bytes()).await?;
    writer.write_all(&body).await
}

pub async fn read_client_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<ClientFrame>> {
    read_body(reader).await?.map(decode_client).transpose()
}

pub async fn write_client_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &ClientFrame,
) -> io::Result<()> {
    write_body(writer, client_body(frame)?).await
}

pub async fn read_server_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<ServerFrame>> {
    read_body(reader).await?.map(decode_server).transpose()
}

pub async fn write_server_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &ServerFrame,
) -> io::Result<()> {
    write_body(writer, server_body(frame)?).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: TerminalSize = TerminalSize {
        columns: 132,
        rows: 43,
    };

    #[tokio::test]
    async fn negotiation_and_binary_data_round_trip_in_each_direction() {
        let clients = [
            ClientFrame::Hello {
                version: VERSION,
                size: SIZE,
            },
            ClientFrame::Input(vec![0, 0xff, b'\r', b'\n']),
            ClientFrame::Resize(TerminalSize {
                columns: 80,
                rows: 24,
            }),
            ClientFrame::EndInput,
        ];
        let mut bytes = Vec::new();
        for frame in &clients {
            write_client_frame(&mut bytes, frame).await.unwrap();
        }
        let mut input = bytes.as_slice();
        for expected in clients {
            assert_eq!(read_client_frame(&mut input).await.unwrap(), Some(expected));
        }
        assert_eq!(read_client_frame(&mut input).await.unwrap(), None);

        let servers = [
            ServerFrame::Ready {
                version: VERSION,
                size: SIZE,
            },
            ServerFrame::Output(vec![0x1b, b'[', b'2', b'J', 0xff]),
            ServerFrame::Exited { code: Some(-1) },
            ServerFrame::Exited { code: None },
            ServerFrame::Error {
                message: "Terminal could not start".into(),
            },
        ];
        let mut bytes = Vec::new();
        for frame in &servers {
            write_server_frame(&mut bytes, frame).await.unwrap();
        }
        let mut input = bytes.as_slice();
        for expected in servers {
            assert_eq!(read_server_frame(&mut input).await.unwrap(), Some(expected));
        }
        assert_eq!(read_server_frame(&mut input).await.unwrap(), None);
    }

    #[tokio::test]
    async fn partial_prefix_and_body_are_not_clean_eof() {
        for bytes in [&[0u8][..], &[0, 0, 0, 5, 2, 1][..]] {
            let mut input = bytes;
            assert_eq!(
                read_client_frame(&mut input).await.unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof,
            );
        }
    }

    #[tokio::test]
    async fn invalid_outgoing_frames_write_no_prefix() {
        for frame in [
            ClientFrame::Hello {
                version: 2,
                size: SIZE,
            },
            ClientFrame::Resize(TerminalSize {
                columns: 0,
                rows: 24,
            }),
            ClientFrame::Input(Vec::new()),
            ClientFrame::Input(vec![0; MAX_DATA_BYTES + 1]),
        ] {
            let mut bytes = Vec::new();
            assert!(write_client_frame(&mut bytes, &frame).await.is_err());
            assert!(bytes.is_empty());
        }
    }

    #[tokio::test]
    async fn maximum_data_frame_fits_and_oversized_prefix_fails_before_body() {
        let frame = ClientFrame::Input(vec![0xff; MAX_DATA_BYTES]);
        let mut bytes = Vec::new();
        write_client_frame(&mut bytes, &frame).await.unwrap();
        assert_eq!(
            read_client_frame(&mut bytes.as_slice()).await.unwrap(),
            Some(frame)
        );
        let prefix = ((MAX_FRAME_BODY_BYTES + 1) as u32).to_be_bytes();
        assert_eq!(
            read_client_frame(&mut prefix.as_slice())
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData,
        );
    }

    #[test]
    fn direction_and_fixed_frame_shapes_are_strict() {
        assert!(decode_client(vec![0x82, 1]).is_err());
        assert!(decode_server(vec![2, 1]).is_err());
        assert!(decode_client(vec![4, 0]).is_err());
        assert!(decode_server(vec![0x83, 1, 0]).is_err());
        assert!(decode_server(vec![0x83, 0, 0]).is_err());
        assert!(decode_server(vec![0x84, 0xff]).is_err());
        assert!(decode_client(vec![3, 0, 80, 0, 0]).is_err());
    }

    #[tokio::test]
    async fn fragmented_delivery_preserves_frame_boundaries() {
        let frame = ClientFrame::Input(vec![0, 1, 2, 3, 0xff]);
        let mut encoded = Vec::new();
        write_client_frame(&mut encoded, &frame).await.unwrap();
        let (mut writer, mut reader) = tokio::io::duplex(1);
        let send = tokio::spawn(async move {
            for byte in encoded {
                writer.write_all(&[byte]).await.unwrap();
            }
            writer.shutdown().await.unwrap();
        });
        assert_eq!(read_client_frame(&mut reader).await.unwrap(), Some(frame));
        assert_eq!(read_client_frame(&mut reader).await.unwrap(), None);
        send.await.unwrap();
    }
}
