//! Bounded per-session control for managed local shell hosts.
//!
//! Control is separate from the raw data socket so blocked stdin/output cannot
//! hide cancellation. A read/write future owns its frame until completion; only
//! cancel it when permanently closing that control connection.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const CONTROL_VERSION: u16 = 1;
pub const MAX_CONTROL_FRAME_BYTES: usize = 4096;
pub const MAX_SESSION_ID_BYTES: usize = 256;
pub const MAX_CONTROL_ERROR_BYTES: usize = 1024;
pub const CAPABILITY_BYTES: usize = 32;

/// A local publication or single-use data-attachment capability.
#[derive(Clone, PartialEq, Eq)]
pub struct ControlCapability([u8; CAPABILITY_BYTES]);

impl ControlCapability {
    pub fn generate() -> io::Result<Self> {
        let mut bytes = [0; CAPABILITY_BYTES];
        getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
        Ok(Self(bytes))
    }

    pub fn from_hex(value: &str) -> io::Result<Self> {
        if value.len() != CAPABILITY_BYTES * 2 {
            return Err(invalid("control capability has an invalid length"));
        }
        let mut bytes = [0; CAPABILITY_BYTES];
        for (out, pair) in bytes.iter_mut().zip(value.as_bytes().as_chunks::<2>().0) {
            *out = (hex_digit(pair[0])? << 4) | hex_digit(pair[1])?;
        }
        Ok(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8; CAPABILITY_BYTES] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut value = String::with_capacity(CAPABILITY_BYTES * 2);
        for byte in self.0 {
            value.push(char::from(DIGITS[usize::from(byte >> 4)]));
            value.push(char::from(DIGITS[usize::from(byte & 15)]));
        }
        value
    }
}

fn hex_digit(byte: u8) -> io::Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(invalid("control capability must be lowercase hexadecimal")),
    }
}

impl fmt::Debug for ControlCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ControlCapability(<redacted>)")
    }
}

impl Serialize for ControlCapability {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ControlCapability {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::from_hex(&value).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostEndpoint {
    pub port: u16,
    pub capability: ControlCapability,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupReason {
    Completed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlFrame {
    Begin {
        version: u16,
        session_id: String,
        attempt: String,
        capability: ControlCapability,
        #[serde(default)]
        local_echo: bool,
    },
    ReadyData {
        version: u16,
        session_id: String,
        attempt: String,
        port: u16,
        token: ControlCapability,
    },
    Start {
        session_id: String,
        attempt: String,
    },
    Started {
        session_id: String,
        attempt: String,
    },
    Cancel {
        session_id: String,
        attempt: String,
    },
    CleanupComplete {
        session_id: String,
        attempt: String,
        reason: CleanupReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

impl ControlFrame {
    pub fn identity(&self) -> (&str, &str) {
        match self {
            Self::Begin {
                session_id,
                attempt,
                ..
            }
            | Self::ReadyData {
                session_id,
                attempt,
                ..
            }
            | Self::Start {
                session_id,
                attempt,
            }
            | Self::Started {
                session_id,
                attempt,
            }
            | Self::Cancel {
                session_id,
                attempt,
            }
            | Self::CleanupComplete {
                session_id,
                attempt,
                ..
            } => (session_id, attempt),
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        let (session_id, attempt) = self.identity();
        if session_id.is_empty()
            || session_id.len() > MAX_SESSION_ID_BYTES
            || attempt.is_empty()
            || attempt.len() > MAX_SESSION_ID_BYTES
        {
            return Err(invalid("control frame has an invalid session identity"));
        }
        match self {
            Self::Begin { version, .. } | Self::ReadyData { version, .. }
                if *version != CONTROL_VERSION =>
            {
                return Err(invalid("unsupported controlled host version"));
            }
            Self::ReadyData { port: 0, .. } => {
                return Err(invalid("controlled data endpoint has an invalid port"));
            }
            Self::CleanupComplete {
                error: Some(error), ..
            } if error.len() > MAX_CONTROL_ERROR_BYTES => {
                return Err(invalid("control cleanup error exceeds its bound"));
            }
            _ => {}
        }
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Read one complete frame. EOF between frames is distinct from a partial frame.
///
/// Keep this future owned through completion, or permanently close the stream
/// if cancelling it; resuming another read after cancellation loses framing.
pub async fn read_control_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<ControlFrame>> {
    let frame: Option<ControlFrame> =
        read_bounded_json_frame(reader, MAX_CONTROL_FRAME_BYTES).await?;
    if let Some(frame) = &frame {
        frame.validate()?;
    }
    Ok(frame)
}

/// Write one complete frame. Cancel only when permanently closing the stream.
pub async fn write_control_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &ControlFrame,
) -> io::Result<()> {
    frame.validate()?;
    write_bounded_json_frame(writer, frame, MAX_CONTROL_FRAME_BYTES).await
}

// Shared by the independently bounded host-control and local forward-lease codecs.
// A cancelled partial operation requires permanently closing its stream.
pub(crate) async fn read_bounded_json_frame<R, T>(
    reader: &mut R,
    maximum: usize,
) -> io::Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    let mut prefix = [0; 4];
    if reader.read(&mut prefix[..1]).await? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut prefix[1..]).await?;
    let length = u32::from_be_bytes(prefix) as usize;
    if length == 0 || length > maximum {
        return Err(invalid("JSON frame exceeds its bound"));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|_| invalid("invalid JSON frame"))
}

pub(crate) async fn write_bounded_json_frame<W, T>(
    writer: &mut W,
    value: &T,
    maximum: usize,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize + ?Sized,
{
    let bytes = serde_json::to_vec(value).map_err(|_| invalid("could not encode JSON frame"))?;
    if bytes.is_empty() || bytes.len() > maximum {
        return Err(invalid("JSON frame exceeds its bound"));
    }
    let length = u32::try_from(bytes.len()).map_err(|_| invalid("JSON frame exceeds its bound"))?;
    writer.write_all(&length.to_be_bytes()).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_local_echo_defaults_off_and_keeps_previous_readers_usable() {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum PreviousFrame {
            Begin {
                version: u16,
                session_id: String,
                attempt: String,
                capability: ControlCapability,
            },
        }
        let previous = serde_json::json!({
            "type": "begin",
            "version": CONTROL_VERSION,
            "session_id": "owned-session",
            "attempt": "owned-attempt",
            "capability": "a1".repeat(32),
        });
        assert!(matches!(
            serde_json::from_value::<ControlFrame>(previous).unwrap(),
            ControlFrame::Begin {
                local_echo: false,
                ..
            }
        ));
        for local_echo in [false, true] {
            let frame = ControlFrame::Begin {
                version: CONTROL_VERSION,
                session_id: "owned-session".into(),
                attempt: "owned-attempt".into(),
                capability: ControlCapability::from_hex(&"a1".repeat(32)).unwrap(),
                local_echo,
            };
            let value = serde_json::to_value(&frame).unwrap();
            assert_eq!(
                serde_json::from_value::<ControlFrame>(value.clone()).unwrap(),
                frame
            );
            let PreviousFrame::Begin {
                version,
                session_id,
                attempt,
                capability,
            } = serde_json::from_value(value).unwrap();
            assert_eq!(version, CONTROL_VERSION);
            assert_eq!(session_id, "owned-session");
            assert_eq!(attempt, "owned-attempt");
            assert_eq!(
                capability,
                ControlCapability::from_hex(&"a1".repeat(32)).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn control_handshake_and_cleanup_survive_fragmented_io() {
        let frames = vec![
            ControlFrame::Begin {
                version: CONTROL_VERSION,
                session_id: "owned-session".into(),
                attempt: "owned-attempt".into(),
                capability: ControlCapability::from_hex(&"a1".repeat(32)).unwrap(),
                local_echo: true,
            },
            ControlFrame::Started {
                session_id: "owned-session".into(),
                attempt: "owned-attempt".into(),
            },
            ControlFrame::CleanupComplete {
                session_id: "owned-session".into(),
                attempt: "owned-attempt".into(),
                reason: CleanupReason::Cancelled,
                error: None,
            },
        ];
        let expected = frames.clone();
        // A tiny buffer forces prefix/body fragmentation without any real socket.
        let (mut writer, mut reader) = tokio::io::duplex(7);
        let send = tokio::spawn(async move {
            for frame in frames {
                write_control_frame(&mut writer, &frame).await.unwrap();
            }
            writer.shutdown().await.unwrap();
        });
        for frame in expected {
            assert_eq!(read_control_frame(&mut reader).await.unwrap(), Some(frame));
        }
        assert_eq!(read_control_frame(&mut reader).await.unwrap(), None);
        send.await.unwrap();
    }

    #[tokio::test]
    async fn partial_control_frame_is_not_a_clean_disconnect() {
        let mut partial: &[u8] = &[0, 0, 0, 20, b'{'];
        assert_eq!(
            read_control_frame(&mut partial).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let mut oversized: &[u8] = &((MAX_CONTROL_FRAME_BYTES + 1) as u32).to_be_bytes();
        assert_eq!(
            read_control_frame(&mut oversized).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn unsupported_control_version_is_rejected_before_output() {
        let frame = ControlFrame::Begin {
            version: CONTROL_VERSION + 1,
            session_id: "owned-session".into(),
            attempt: "owned-attempt".into(),
            capability: ControlCapability::from_hex(&"b2".repeat(32)).unwrap(),
            local_echo: false,
        };
        let mut output = Vec::new();
        assert_eq!(
            write_control_frame(&mut output, &frame)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(output.is_empty());
    }

    #[test]
    fn control_capability_round_trip_redacts_debug() {
        let hex = "b3".repeat(32);
        let capability = ControlCapability::from_hex(&hex).unwrap();
        let endpoint = HostEndpoint {
            port: 12345,
            capability,
        };
        let json = serde_json::to_vec(&endpoint).unwrap();
        assert_eq!(
            serde_json::from_slice::<HostEndpoint>(&json).unwrap(),
            endpoint
        );
        assert!(!format!("{endpoint:?}").contains(&hex));
        assert_eq!(endpoint.capability.as_bytes(), &[0xb3; 32]);
        assert!(ControlCapability::from_hex(&"B3".repeat(32)).is_err());
    }
}
