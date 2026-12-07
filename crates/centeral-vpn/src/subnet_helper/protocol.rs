//! Separate subnet framing. Receipts describe the original helper; parsing grants no authority.
use super::spec::{Fields, MTU, Spec};
use serde::{Deserialize, Serialize};
use std::io;

pub const MAGIC: [u8; 4] = *b"CSH1";
pub const MAX_FRAME: usize = 8192;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Provider,
    Helper,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub allocation: [u8; 16],
    pub provider_instance: [u8; 16],
    pub session: String,
    pub generation: u64,
}
impl Binding {
    pub fn of(spec: &Spec) -> Self {
        let f = spec.fields();
        Self {
            allocation: f.allocation,
            provider_instance: f.provider_instance,
            session: f.session.clone(),
            generation: f.generation,
        }
    }
    fn valid(&self) -> bool {
        self.allocation != [0; 16]
            && self.provider_instance != [0; 16]
            && self.generation != 0
            && !self.session.is_empty()
            && self.session.len() <= 256
            && !self.session.chars().any(char::is_control)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    InvalidBinding,
    CapabilityUnavailable,
    AuthorityChanged,
    NativeWriteUnknown,
    CleanupPending,
}
/// Fixed kernel witness bound, not a count of concurrent connections.
pub const ROUTER_FLOW_CAPACITY: u16 = 1024;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum RouterStatus {
    Observed { recorded: u16 },
    ObservationUnavailable,
}
impl RouterStatus {
    pub fn valid(self) -> bool {
        !matches!(self, Self::Observed { recorded } if recorded > ROUTER_FLOW_CAPACITY)
    }
    pub fn notice(self) -> Option<&'static str> {
        match self {
            Self::Observed { recorded } if recorded == ROUTER_FLOW_CAPACITY => Some(
                "This subnet session cannot start new connections because its capacity is full. Existing connections remain available.",
            ),
            Self::Observed { .. } => None,
            Self::ObservationUnavailable => Some(
                "Subnet connection capacity could not be checked. Availability for new connections is unknown.",
            ),
        }
    }
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Frame {
    Started {
        provider_pid: u32,
    },
    Open {
        provider_pid: u32,
        fields: Fields,
    },
    Prepared {
        binding: Binding,
        ifindex: u32,
        ifname: String,
    },
    Enable {
        binding: Binding,
    },
    Enabled {
        binding: Binding,
    },
    PacketToTun {
        binding: Binding,
        id: u64,
        bytes: Vec<u8>,
    },
    PacketFromTun {
        binding: Binding,
        id: u64,
        bytes: Vec<u8>,
    },
    Written {
        binding: Binding,
        id: u64,
        bytes: u16,
    },
    NotAttempted {
        binding: Binding,
        id: u64,
    },
    Stop {
        binding: Binding,
    },
    Heartbeat {
        binding: Binding,
        sequence: u64,
    },
    WriterClosed {
        binding: Binding,
    },
    ResourcesClosed {
        binding: Binding,
    },
    Failed {
        binding: Binding,
        code: Failure,
    },
    RouterStatus {
        binding: Binding,
        sequence: u64,
        status: RouterStatus,
    },
}
impl Frame {
    pub fn side(&self) -> Side {
        match self {
            Self::Open { .. }
            | Self::Enable { .. }
            | Self::PacketToTun { .. }
            | Self::Stop { .. }
            | Self::Heartbeat { .. } => Side::Provider,
            _ => Side::Helper,
        }
    }
    pub fn binding(&self) -> Option<&Binding> {
        match self {
            Self::Started { .. } | Self::Open { .. } => None,
            Self::Prepared { binding, .. }
            | Self::Enable { binding }
            | Self::Enabled { binding }
            | Self::PacketToTun { binding, .. }
            | Self::PacketFromTun { binding, .. }
            | Self::Written { binding, .. }
            | Self::NotAttempted { binding, .. }
            | Self::Stop { binding }
            | Self::Heartbeat { binding, .. }
            | Self::WriterClosed { binding }
            | Self::ResourcesClosed { binding }
            | Self::Failed { binding, .. }
            | Self::RouterStatus { binding, .. } => Some(binding),
        }
    }
    pub fn validate(&self) -> io::Result<()> {
        if self.binding().is_some_and(|b| !b.valid()) {
            return Err(invalid());
        }
        match self {
            Self::Started { provider_pid } if *provider_pid == 0 => return Err(invalid()),
            Self::Open {
                provider_pid,
                fields,
            } => {
                if *provider_pid == 0 {
                    return Err(invalid());
                }
                Spec::new(fields.clone()).map_err(|_| invalid())?;
            }
            Self::Prepared {
                ifindex, ifname, ..
            } => {
                if !(crate::ip_plan::OwnedLinkName {
                    index: *ifindex,
                    name: ifname.clone(),
                })
                .valid()
                {
                    return Err(invalid());
                }
            }
            Self::PacketToTun { id, bytes, .. } | Self::PacketFromTun { id, bytes, .. } => {
                if *id == 0
                    || *id > i64::MAX as u64
                    || !(20..=usize::from(MTU)).contains(&bytes.len())
                {
                    return Err(invalid());
                }
            }
            Self::Written { id, bytes, .. }
                if *id == 0 || *id > i64::MAX as u64 || !(20..=MTU).contains(bytes) =>
            {
                return Err(invalid());
            }
            Self::NotAttempted { id, .. } if *id == 0 || *id > i64::MAX as u64 => {
                return Err(invalid());
            }
            Self::Heartbeat { sequence, .. } if *sequence == 0 => return Err(invalid()),
            Self::RouterStatus {
                sequence, status, ..
            } if *sequence == 0 || !status.valid() => return Err(invalid()),
            _ => {}
        }
        Ok(())
    }
    pub fn encode(&self, sender: Side) -> io::Result<Vec<u8>> {
        self.validate()?;
        if self.side() != sender {
            return Err(invalid());
        }
        let payload = serde_json::to_vec(self).map_err(|_| invalid())?;
        if payload.len() > MAX_FRAME {
            return Err(invalid());
        }
        let mut bytes = Vec::with_capacity(payload.len() + 8);
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&payload);
        Ok(bytes)
    }
    pub fn decode(payload: &[u8], sender: Side) -> io::Result<Self> {
        if payload.is_empty() || payload.len() > MAX_FRAME {
            return Err(invalid());
        }
        let value: Self = serde_json::from_slice(payload).map_err(|_| invalid())?;
        value.validate()?;
        if value.side() != sender {
            return Err(invalid());
        }
        Ok(value)
    }
}
pub(super) fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid original subnet helper frame",
    )
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Started { .. } => "Started",
            Self::Open { .. } => "Open",
            Self::Prepared { .. } => "Prepared",
            Self::Enable { .. } => "Enable",
            Self::Enabled { .. } => "Enabled",
            Self::PacketToTun { .. } => "PacketToTun",
            Self::PacketFromTun { .. } => "PacketFromTun",
            Self::Written { .. } => "Written",
            Self::NotAttempted { .. } => "NotAttempted",
            Self::Stop { .. } => "Stop",
            Self::Heartbeat { .. } => "Heartbeat",
            Self::WriterClosed { .. } => "WriterClosed",
            Self::ResourcesClosed { .. } => "ResourcesClosed",
            Self::Failed { .. } => "Failed",
            Self::RouterStatus { .. } => "RouterStatus",
        };
        formatter.write_str(name)
    }
}
