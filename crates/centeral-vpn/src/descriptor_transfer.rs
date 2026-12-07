//! Bounded single-descriptor framing over an already authenticated private Unix stream.
//! No listener, credentials, authorization or mark is created here. One writer/reader owns a stream.
#![forbid(unsafe_code)]

use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};

const HEADER: usize = 8;
const MAX_METADATA: usize = 2048;

#[must_use = "retain partial send state; never resend a descriptor after any bytes were delivered"]
pub struct DescriptorSend {
    bytes: Vec<u8>,
    offset: usize,
    descriptor: OwnedFd,
    failed: bool,
}
impl DescriptorSend {
    pub fn new(metadata: &[u8], descriptor: OwnedFd) -> io::Result<Self> {
        if metadata.is_empty() || metadata.len() > MAX_METADATA {
            return Err(invalid("Descriptor metadata length is invalid"));
        }
        let mut bytes = b"CVFD\x01\x00".to_vec();
        bytes.extend_from_slice(&(metadata.len() as u16).to_be_bytes());
        bytes.extend_from_slice(metadata);
        Ok(Self {
            bytes,
            offset: 0,
            descriptor,
            failed: false,
        })
    }
    /// Nonblocking one-syscall progress. Waiting for writable readiness may be canceled; this
    /// object retains its exact offset. Completion means bytes sent, not helper acknowledgment.
    pub fn try_progress(&mut self, stream: &impl AsFd) -> io::Result<bool> {
        if self.failed {
            return Err(invalid("Descriptor channel is permanently failed"));
        }
        if self.offset == self.bytes.len() {
            return Ok(true);
        }
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        let descriptors = [self.descriptor.as_fd()];
        if self.offset == 0 && !ancillary.push(SendAncillaryMessage::ScmRights(&descriptors)) {
            self.failed = true;
            return Err(invalid("Descriptor control buffer is too small"));
        }
        match sendmsg(
            stream,
            &[IoSlice::new(&self.bytes[self.offset..])],
            &mut ancillary,
            SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
        ) {
            Ok(0) => {
                self.failed = true;
                Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "Descriptor stream made no progress",
                ))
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
    pub fn descriptor(&self) -> &OwnedFd {
        &self.descriptor
    }
    pub fn bytes_delivered(&self) -> usize {
        self.offset
    }
}

#[must_use = "retain the same receiver through partial frames; consume only after full validation"]
pub struct DescriptorReceive {
    header: [u8; HEADER],
    header_read: usize,
    metadata: Vec<u8>,
    metadata_read: usize,
    descriptor: Option<OwnedFd>,
    failed: bool,
}
impl Default for DescriptorReceive {
    fn default() -> Self {
        Self {
            header: [0; HEADER],
            header_read: 0,
            metadata: vec![],
            metadata_read: 0,
            descriptor: None,
            failed: false,
        }
    }
}
pub struct ReceivedDescriptor {
    pub metadata: Vec<u8>,
    pub descriptor: OwnedFd,
}
impl DescriptorReceive {
    /// Reads only the remaining bytes of this frame, never the beginning of another. Ancillary
    /// ownership is accepted exactly once on the first positive read, and is never silently lost.
    pub fn try_progress(&mut self, stream: &impl AsFd) -> io::Result<bool> {
        if self.failed {
            return Err(invalid("Descriptor channel is permanently failed"));
        }
        if self.complete() {
            return Ok(true);
        }
        let first_read = self.header_read == 0;
        let reading_header = self.header_read < HEADER;
        let buffer = if reading_header {
            &mut self.header[self.header_read..]
        } else {
            &mut self.metadata[self.metadata_read..]
        };
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let message = match recvmsg(
            stream,
            &mut [IoSliceMut::new(buffer)],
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
        let mut received = Vec::new();
        let mut other_control = false;
        for message in ancillary.drain() {
            match message {
                RecvAncillaryMessage::ScmRights(descriptors) => received.extend(descriptors),
                _ => other_control = true,
            }
        }
        if message.bytes == 0
            || message
                .flags
                .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC)
            || other_control
            || (first_read && received.len() != 1)
            || (!first_read && !received.is_empty())
        {
            self.failed = true;
            self.descriptor.take();
            return Err(invalid(
                "Descriptor stream ended or supplied unexpected/truncated ancillary data",
            ));
        }
        if first_read {
            self.descriptor = received.pop();
        }
        if reading_header {
            self.header_read += message.bytes;
            if self.header_read == HEADER {
                if &self.header[..6] != b"CVFD\x01\x00" {
                    self.failed = true;
                    self.descriptor.take();
                    return Err(invalid("Invalid descriptor frame header"));
                }
                let count = usize::from(u16::from_be_bytes([self.header[6], self.header[7]]));
                if count == 0 || count > MAX_METADATA {
                    self.failed = true;
                    self.descriptor.take();
                    return Err(invalid("Descriptor metadata length is invalid"));
                }
                self.metadata.resize(count, 0);
            }
        } else {
            self.metadata_read += message.bytes;
        }
        Ok(self.complete())
    }
    pub fn complete(&self) -> bool {
        !self.failed
            && self.header_read == HEADER
            && !self.metadata.is_empty()
            && self.metadata_read == self.metadata.len()
            && self.descriptor.is_some()
    }
    pub fn into_frame(mut self) -> io::Result<ReceivedDescriptor> {
        if !self.complete() {
            return Err(invalid("Descriptor frame is not complete"));
        }
        Ok(ReceivedDescriptor {
            metadata: self.metadata,
            descriptor: self.descriptor.take().expect("complete frame has one FD"),
        })
    }
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    #[test]
    fn owned_socket_pair_preserves_metadata_and_one_descriptor() {
        let (writer, reader) = UnixStream::pair().unwrap();
        let (payload, mut payload_peer) = UnixStream::pair().unwrap();
        let mut send = DescriptorSend::new(b"owned-operation-one", payload.into()).unwrap();
        assert!(send.try_progress(&writer).unwrap());
        let offset = send.bytes_delivered();
        assert!(send.try_progress(&writer).unwrap());
        assert_eq!(send.bytes_delivered(), offset); // completed state never sends another descriptor
        let mut receive = DescriptorReceive::default();
        for _ in 0..4 {
            if receive.try_progress(&reader).unwrap() {
                break;
            }
        }
        let frame = receive.into_frame().unwrap();
        assert_eq!(frame.metadata, b"owned-operation-one");
        let mut transferred = UnixStream::from(frame.descriptor);
        use std::io::{Read, Write};
        transferred.write_all(b"x").unwrap();
        let mut byte = [0];
        payload_peer.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");
    }
    #[test]
    fn missing_descriptor_poisoned_without_accepting_a_later_frame() {
        let (mut writer, reader) = UnixStream::pair().unwrap();
        use std::io::Write;
        writer.write_all(b"CVFD\x01\x00\x00\x01x").unwrap();
        let mut receive = DescriptorReceive::default();
        assert!(receive.try_progress(&reader).is_err());
        assert!(receive.try_progress(&reader).is_err());
        assert!(!receive.complete());
    }
}

#[cfg(test)]
#[path = "descriptor_transfer_regressions.rs"]
mod regression_tests;
