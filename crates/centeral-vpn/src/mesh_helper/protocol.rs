//! Fixed mesh-only frames. Parsing grants no account or kernel-resource authority.
use super::spec::{HostBinding, HostFields, MeshLeaseSpec, PeerBinding, SpecFields};
use serde::{Deserialize, Serialize};
use std::io;

fn disabled(value: &bool) -> bool {
    !*value
}

pub(crate) const ARGUMENT: &str = "--device-mesh-stdio-v1";
pub(crate) const MAGIC: [u8; 4] = *b"CMH1";
pub(crate) const MAX_FRAME: usize = 8192;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    Provider,
    Helper,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WirePeer {
    pub host: [u8; 16],
    pub sequence: u64,
    pub lease: [u8; 16],
}
impl WirePeer {
    pub(crate) fn checked(self) -> io::Result<PeerBinding> {
        if self.host == [0; 16] || self.lease == [0; 16] || self.sequence == 0 {
            return Err(invalid());
        }
        Ok(PeerBinding {
            host: self.host,
            sequence: self.sequence,
            lease: self.lease,
        })
    }
}
impl From<PeerBinding> for WirePeer {
    fn from(value: PeerBinding) -> Self {
        Self {
            host: value.host,
            sequence: value.sequence,
            lease: value.lease,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    InvalidBinding,
    NativeUnavailable,
    PermissionChanged,
    CleanupPending,
    PacketWriteFailed,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Frame {
    /// Verified fixed-role child is running; no TUN or route has been created.
    HelperStarted {
        provider_pid: u32,
    },
    OpenHost {
        #[serde(default, skip_serializing_if = "disabled")]
        device_names: bool,
        #[serde(default, skip_serializing_if = "disabled")]
        device_name_aliases: bool,
        host: HostFields,
        provider_pid: u32,
        underlays: Vec<std::net::IpAddr>,
    },
    NameQuery {
        host: [u8; 16],
        id: u64,
        device: [u8; 32],
    },
    NameAnswer {
        host: [u8; 16],
        id: u64,
        answer: super::dns_codec::NameAnswer,
    },
    NameAliasQuery {
        host: [u8; 16],
        id: u64,
        label: String,
    },
    NameAliasAnswer {
        host: [u8; 16],
        id: u64,
        device: Option<[u8; 32]>,
        answer: super::dns_codec::NameAnswer,
    },
    NamesConfigured {
        host: [u8; 16],
    },
    AddPeer {
        peer: SpecFields,
        underlays: Vec<std::net::IpAddr>,
    },
    StopPeer {
        binding: WirePeer,
        cutoff: u64,
    },
    StopHost {
        host: [u8; 16],
    },
    Heartbeat {
        host: [u8; 16],
        sequence: u64,
    },
    PacketToHost {
        binding: WirePeer,
        id: u64,
        bytes: Vec<u8>,
    },
    HostOwned {
        host: [u8; 16],
        ifindex: u32,
        ifname: String,
    },
    PeerInstalled {
        binding: WirePeer,
    },
    PacketFromHost {
        binding: WirePeer,
        id: u64,
        bytes: Vec<u8>,
    },
    PacketWritten {
        binding: WirePeer,
        id: u64,
        bytes: u16,
    },
    PacketFailed {
        binding: WirePeer,
        id: u64,
    },
    PeerQuiesced {
        binding: WirePeer,
        cutoff: u64,
    },
    PeerClosed {
        binding: WirePeer,
    },
    HostClosed {
        host: [u8; 16],
    },
    Failed {
        host: [u8; 16],
        peer: Option<WirePeer>,
        code: Failure,
    },
}
impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::HelperStarted { .. } => "HelperStarted",
            Self::OpenHost { .. } => "OpenHost",
            Self::NameQuery { .. } => "NameQuery",
            Self::NameAnswer { .. } => "NameAnswer",
            Self::NameAliasQuery { .. } => "NameAliasQuery",
            Self::NameAliasAnswer { .. } => "NameAliasAnswer",
            Self::NamesConfigured { .. } => "NamesConfigured",
            Self::AddPeer { .. } => "AddPeer",
            Self::StopPeer { .. } => "StopPeer",
            Self::StopHost { .. } => "StopHost",
            Self::Heartbeat { .. } => "Heartbeat",
            Self::PacketToHost { .. } => "PacketToHost",
            Self::HostOwned { .. } => "HostOwned",
            Self::PeerInstalled { .. } => "PeerInstalled",
            Self::PacketFromHost { .. } => "PacketFromHost",
            Self::PacketWritten { .. } => "PacketWritten",
            Self::PacketFailed { .. } => "PacketFailed",
            Self::PeerQuiesced { .. } => "PeerQuiesced",
            Self::PeerClosed { .. } => "PeerClosed",
            Self::HostClosed { .. } => "HostClosed",
            Self::Failed { .. } => "Failed",
        };
        f.write_str(kind)
    }
}
impl Frame {
    pub(crate) fn sender(&self) -> Side {
        match self {
            Self::OpenHost { .. }
            | Self::NameAnswer { .. }
            | Self::NameAliasAnswer { .. }
            | Self::AddPeer { .. }
            | Self::StopPeer { .. }
            | Self::StopHost { .. }
            | Self::Heartbeat { .. }
            | Self::PacketToHost { .. } => Side::Provider,
            _ => Side::Helper,
        }
    }
    pub(crate) fn validate(&self) -> io::Result<()> {
        match self {
            Self::HelperStarted { provider_pid } => {
                if *provider_pid == 0 {
                    return Err(invalid());
                }
            }
            Self::OpenHost {
                device_names,
                device_name_aliases,
                host,
                provider_pid,
                underlays,
            } => {
                validate_underlays(underlays)?;
                if *device_name_aliases && !*device_names {
                    return Err(invalid());
                }
                if *provider_pid == 0 {
                    return Err(invalid());
                }
                HostBinding::new(host.clone()).map_err(|_| invalid())?;
            }
            Self::NameQuery { host, id, .. } | Self::NameAnswer { host, id, .. } => {
                host_id(*host)?;
                if *id == 0 {
                    return Err(invalid());
                }
            }
            Self::NameAliasQuery { host, id, label } => {
                host_id(*host)?;
                if *id == 0
                    || super::dns_codec::alias_label(label).as_deref() != Some(label.as_str())
                {
                    return Err(invalid());
                }
            }
            Self::NameAliasAnswer {
                host,
                id,
                device,
                answer,
            } => {
                host_id(*host)?;
                if *id == 0
                    || device.is_some()
                        != matches!(answer, super::dns_codec::NameAnswer::Address(_))
                {
                    return Err(invalid());
                }
            }
            Self::NamesConfigured { host } => {
                host_id(*host)?;
            }
            Self::AddPeer { peer, underlays } => {
                validate_underlays(underlays)?;
                MeshLeaseSpec::new(peer.clone()).map_err(|_| invalid())?;
            }
            Self::StopPeer { binding, .. }
            | Self::PeerInstalled { binding }
            | Self::PeerQuiesced { binding, .. }
            | Self::PeerClosed { binding } => {
                binding.checked()?;
            }
            Self::StopHost { host } | Self::HostClosed { host } => {
                host_id(*host)?;
            }
            Self::Heartbeat { host, sequence } => {
                host_id(*host)?;
                if *sequence == 0 {
                    return Err(invalid());
                }
            }
            Self::PacketToHost { binding, id, bytes }
            | Self::PacketFromHost { binding, id, bytes } => {
                binding.checked()?;
                if *id == 0 || !(20..=1280).contains(&bytes.len()) {
                    return Err(invalid());
                }
                // Exact endpoints/MTU and current peer authority are checked by the owning dispatcher.
            }
            Self::PacketWritten { binding, id, bytes } => {
                binding.checked()?;
                if *id == 0 || !(20..=1280).contains(bytes) {
                    return Err(invalid());
                }
            }
            Self::PacketFailed { binding, id } => {
                binding.checked()?;
                if *id == 0 {
                    return Err(invalid());
                }
            }
            Self::HostOwned {
                host,
                ifindex,
                ifname,
            } => {
                host_id(*host)?;
                if !(crate::ip_plan::OwnedLinkName {
                    index: *ifindex,
                    name: ifname.clone(),
                })
                .valid()
                {
                    return Err(invalid());
                }
            }
            Self::Failed { host, peer, .. } => {
                host_id(*host)?;
                if let Some(peer) = peer {
                    peer.checked()?;
                    if peer.host != *host {
                        return Err(invalid());
                    }
                }
            }
        }
        Ok(())
    }
    pub(crate) fn encode(&self, sender: Side) -> io::Result<Vec<u8>> {
        if self.sender() != sender {
            return Err(invalid());
        }
        self.validate()?;
        let payload = serde_json::to_vec(self).map_err(|_| invalid())?;
        if payload.is_empty() || payload.len() > MAX_FRAME {
            return Err(invalid());
        }
        let mut bytes = Vec::with_capacity(8 + payload.len());
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&payload);
        Ok(bytes)
    }
    pub(crate) fn decode(payload: &[u8], sender: Side) -> io::Result<Self> {
        if payload.is_empty() || payload.len() > MAX_FRAME {
            return Err(invalid());
        }
        let frame: Self = serde_json::from_slice(payload).map_err(|_| invalid())?;
        if frame.sender() != sender {
            return Err(invalid());
        }
        frame.validate()?;
        Ok(frame)
    }
}
fn host_id(host: [u8; 16]) -> io::Result<()> {
    if host == [0; 16] {
        Err(invalid())
    } else {
        Ok(())
    }
}
pub(super) fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid mesh helper frame")
}

fn validate_underlays(values: &[std::net::IpAddr]) -> io::Result<()> {
    if values.is_empty()
        || values.len() > 128
        || values
            .iter()
            .any(|ip| ip.is_unspecified() || ip.is_multicast())
    {
        return Err(invalid());
    }
    Ok(())
}
