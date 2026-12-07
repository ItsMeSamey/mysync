//! Private shared-stream reader/writer candidate. No constructor here authenticates its peer.
#![forbid(unsafe_code)]

use crate::underlay_wire::{
    CONTROL_MAGIC, ControlPacket, DescriptorMetadata, MAX_CONTROL_BYTES,
    MAX_DESCRIPTOR_METADATA_BYTES, decode_control, encode_control,
};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};

pub enum ReceivedFrame {
    Bootstrap {
        bootstrap: crate::client_helper_dispatcher::ClientBootstrap,
        packet_channel: OwnedFd,
    },
    Control(ControlPacket),
    Descriptor {
        metadata: DescriptorMetadata,
        descriptor: OwnedFd,
    },
}

/// One stream has one receiver. It retains bytes and any descriptor across every readiness wait.
#[must_use]
#[derive(Default)]
pub struct FrameReceiver {
    header: [u8; 8],
    header_read: usize,
    payload: Vec<u8>,
    payload_read: usize,
    descriptor: Option<OwnedFd>,
    failed: bool,
    bootstrap_only: bool,
}
impl FrameReceiver {
    pub fn bootstrap_only() -> Self {
        Self {
            bootstrap_only: true,
            ..Self::default()
        }
    }
    pub fn try_progress(&mut self, stream: &impl AsFd) -> io::Result<bool> {
        if self.failed {
            return Err(invalid("Frame receiver has failed"));
        }
        if self.complete() {
            return Ok(true);
        }
        let first = self.header_read == 0;
        let header = self.header_read < 8;
        let target = if header {
            &mut self.header[self.header_read..]
        } else {
            &mut self.payload[self.payload_read..]
        };
        let mut ancillary_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut ancillary = RecvAncillaryBuffer::new(&mut ancillary_space);
        let received = match recvmsg(
            stream,
            &mut [IoSliceMut::new(target)],
            &mut ancillary,
            RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC,
        ) {
            Ok(message) => message,
            Err(error) if error == rustix::io::Errno::AGAIN => {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Err(error) if error == rustix::io::Errno::INTR => {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Err(error) => {
                self.failed = true;
                self.descriptor.take();
                return Err(error.into());
            }
        };
        let mut descriptors = Vec::new();
        let mut other = false;
        for control in ancillary.drain() {
            match control {
                RecvAncillaryMessage::ScmRights(fds) => descriptors.extend(fds),
                _ => other = true,
            }
        }
        if received.bytes == 0 {
            self.failed = true;
            self.descriptor.take();
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if received
            .flags
            .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC)
            || other
            || descriptors.len() > 1
            || (!first && !descriptors.is_empty())
        {
            self.failed = true;
            self.descriptor.take();
            return Err(invalid("Unexpected, truncated or closed ancillary stream"));
        }
        if first {
            self.descriptor = descriptors.pop();
        }
        if header {
            self.header_read += received.bytes;
            if self.header_read == 8 {
                let length = usize::from(u16::from_be_bytes([self.header[6], self.header[7]]));
                let limit = if (self.bootstrap_only
                    && &self.header[..6] == b"CVGI\x01\x00"
                    && self.descriptor.is_some())
                    || (!self.bootstrap_only
                        && self.header[..6] == CONTROL_MAGIC
                        && self.descriptor.is_none())
                {
                    MAX_CONTROL_BYTES
                } else if !self.bootstrap_only
                    && &self.header[..6] == b"CVFD\x01\x00"
                    && self.descriptor.is_some()
                {
                    MAX_DESCRIPTOR_METADATA_BYTES
                } else {
                    self.failed = true;
                    self.descriptor.take();
                    return Err(invalid("Frame magic or descriptor count is invalid"));
                };
                if length == 0 || length > limit {
                    self.failed = true;
                    self.descriptor.take();
                    return Err(invalid("Frame exceeds its bounded payload"));
                }
                self.payload.resize(length, 0);
            }
        } else {
            self.payload_read += received.bytes;
        }
        Ok(self.complete())
    }
    pub fn complete(&self) -> bool {
        !self.failed
            && self.header_read == 8
            && !self.payload.is_empty()
            && self.payload_read == self.payload.len()
    }
    pub fn is_pristine(&self) -> bool {
        !self.failed
            && self.header_read == 0
            && self.payload.is_empty()
            && self.descriptor.is_none()
    }
    /// Consuming a completed frame creates no opportunity to replay its descriptor.
    pub fn into_frame(mut self) -> io::Result<ReceivedFrame> {
        if !self.complete() {
            return Err(invalid("Frame is incomplete"));
        }
        if self.bootstrap_only {
            let bootstrap = serde_json::from_slice(&self.payload)
                .map_err(|_| invalid("Invalid bootstrap payload"))?;
            Ok(ReceivedFrame::Bootstrap {
                bootstrap,
                packet_channel: self
                    .descriptor
                    .take()
                    .ok_or_else(|| invalid("Bootstrap packet channel is absent"))?,
            })
        } else if let Some(descriptor) = self.descriptor.take() {
            let metadata = serde_json::from_slice(&self.payload)
                .map_err(|_| invalid("Invalid descriptor metadata"))?;
            Ok(ReceivedFrame::Descriptor {
                metadata,
                descriptor,
            })
        } else {
            let mut frame = self.header.to_vec();
            frame.extend_from_slice(&self.payload);
            decode_control(&frame)
                .map(ReceivedFrame::Control)
                .map_err(invalid)
        }
    }
}

/// Retain until fully written or permanently closed. A successful send is not remote receipt.
#[must_use]
pub struct ControlSender {
    bytes: Vec<u8>,
    offset: usize,
    failed: bool,
    bootstrap_descriptor: Option<OwnedFd>,
}
impl ControlSender {
    pub fn bootstrap(
        value: &crate::client_helper_dispatcher::ClientBootstrap,
        packet_channel: OwnedFd,
    ) -> io::Result<Self> {
        let payload =
            serde_json::to_vec(value).map_err(|_| invalid("Invalid bootstrap payload"))?;
        if payload.is_empty() || payload.len() > MAX_CONTROL_BYTES {
            return Err(invalid("Bootstrap payload is too large"));
        }
        let mut bytes = b"CVGI\x01\x00".to_vec();
        bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        bytes.extend(payload);
        Ok(Self {
            bytes,
            offset: 0,
            failed: false,
            bootstrap_descriptor: Some(packet_channel),
        })
    }
    pub fn new(packet: &ControlPacket) -> io::Result<Self> {
        Ok(Self {
            bytes: encode_control(packet).map_err(invalid)?,
            offset: 0,
            failed: false,
            bootstrap_descriptor: None,
        })
    }
    pub fn bytes_delivered(&self) -> usize {
        self.offset
    }
    pub fn try_progress(&mut self, stream: &impl AsFd) -> io::Result<bool> {
        if self.failed {
            return Err(invalid("Control sender has failed"));
        }
        if self.offset == self.bytes.len() {
            return Ok(true);
        }
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        let descriptors = self.bootstrap_descriptor.as_ref().map(|fd| [fd.as_fd()]);
        if self.offset == 0
            && let Some(descriptors) = &descriptors
            && !ancillary.push(SendAncillaryMessage::ScmRights(descriptors))
        {
            self.failed = true;
            return Err(invalid("Bootstrap descriptor buffer is unavailable"));
        }
        match sendmsg(
            stream,
            &[IoSlice::new(&self.bytes[self.offset..])],
            &mut ancillary,
            SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
        ) {
            Ok(0) => {
                self.failed = true;
                Err(io::ErrorKind::WriteZero.into())
            }
            Ok(count) => {
                self.offset += count;
                Ok(self.offset == self.bytes.len())
            }
            Err(error) if error == rustix::io::Errno::AGAIN => {
                Err(io::ErrorKind::WouldBlock.into())
            }
            Err(error) if error == rustix::io::Errno::INTR => {
                Err(io::ErrorKind::Interrupted.into())
            }
            Err(error) => {
                self.failed = true;
                Err(error.into())
            }
        }
    }
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
