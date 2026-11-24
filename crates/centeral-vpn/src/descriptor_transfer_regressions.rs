//! Linux-only qualification tests, nested inside descriptor_transfer in a private build copy.
//! No helper ACK/registry tests live here. Never treat the widened sender fixture as a valid frame.
#![forbid(unsafe_code)]

use super::*;
use socket2::SockRef;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const MAX_RIGHTS: usize = 32;
const MAX_TURNS: usize = 65_536;
const DEADLINE: Duration = Duration::from_secs(5);

fn pair() -> (UnixStream, UnixStream) {
    let (left, right) = UnixStream::pair().unwrap();
    left.set_nonblocking(true).unwrap();
    right.set_nonblocking(true).unwrap();
    (left, right)
}

fn payload() -> (OwnedFd, UnixStream) {
    let (owned, peer) = pair();
    (owned.into(), peer)
}

fn read_probe(peer: &mut UnixStream) -> io::Result<usize> {
    for _ in 0..16 {
        match peer.read(&mut [0; 1]) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
    panic!("owned payload peer repeatedly interrupted");
}

fn assert_open(peer: &mut UnixStream) {
    assert_eq!(
        read_probe(peer).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

fn assert_closed(peer: &mut UnixStream) {
    // No payload was sent on this private pair. EOF proves every copy of its
    // opposite endpoint closed, including any received/queued SCM_RIGHTS copies.
    // This needs no raw-FD recycling assumption, /proc access or privileged probe.
    assert_eq!(
        read_probe(peer).unwrap(),
        0,
        "all copies of owned descriptor must close"
    );
}

fn frame(metadata: &[u8]) -> Vec<u8> {
    assert!(!metadata.is_empty() && metadata.len() <= MAX_METADATA);
    let mut bytes = b"CVFD\x01\x00".to_vec();
    bytes.extend_from_slice(&(metadata.len() as u16).to_be_bytes());
    bytes.extend_from_slice(metadata);
    bytes
}

fn send_piece(writer: &UnixStream, bytes: &[u8], rights: &[OwnedFd]) {
    assert!(!bytes.is_empty() && rights.len() <= MAX_RIGHTS);
    for _ in 0..16 {
        let descriptors: Vec<_> = rights.iter().map(AsFd::as_fd).collect();
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_RIGHTS))];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        if !rights.is_empty() {
            assert!(ancillary.push(SendAncillaryMessage::ScmRights(&descriptors)));
        }
        match sendmsg(
            writer,
            &[IoSlice::new(bytes)],
            &mut ancillary,
            SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
        ) {
            Ok(count) => {
                assert_eq!(
                    count,
                    bytes.len(),
                    "small empty-queue fixture must send its complete piece"
                );
                return;
            }
            Err(error) if error == rustix::io::Errno::INTR => {}
            Err(error) => panic!("owned fixture send failed: {error}"),
        }
    }
    panic!("owned fixture send repeatedly interrupted");
}

fn send_once(send: &mut DescriptorSend, writer: &UnixStream) -> io::Result<bool> {
    for _ in 0..16 {
        let before = send.bytes_delivered();
        match send.try_progress(writer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                assert_eq!(send.bytes_delivered(), before)
            }
            result => return result,
        }
    }
    panic!("owned sender repeatedly interrupted");
}

fn receive_once(receive: &mut DescriptorReceive, reader: &UnixStream) -> io::Result<bool> {
    for _ in 0..16 {
        match receive.try_progress(reader) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
    panic!("owned receiver repeatedly interrupted");
}

fn raw_chunk(reader: &UnixStream) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
    for _ in 0..16 {
        match raw_chunk_once(reader) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
    panic!("owned raw receiver repeatedly interrupted");
}

fn raw_chunk_once(reader: &UnixStream) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
    let mut data = [0; 257];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_RIGHTS))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut space);
    let message = recvmsg(
        reader,
        &mut [IoSliceMut::new(&mut data)],
        &mut ancillary,
        RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC,
    )
    .map_err(io::Error::from)?;
    assert!(
        !message
            .flags
            .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC)
    );
    let mut rights = Vec::new();
    for message in ancillary.drain() {
        match message {
            RecvAncillaryMessage::ScmRights(descriptors) => rights.extend(descriptors),
            _ => panic!("unexpected control message on owned fixture"),
        }
    }
    Ok((data[..message.bytes].to_vec(), rights))
}

fn assert_poisoned(receive: &mut DescriptorReceive, reader: &UnixStream) {
    assert!(!receive.complete());
    assert_eq!(
        receive_once(receive, reader).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn actual_short_send_and_would_block_retain_offset_without_replaying_rights() {
    let (writer, reader) = pair();
    let socket = SockRef::from(&writer);
    socket.set_send_buffer_size(1024).unwrap();
    let capacity = socket.send_buffer_size().unwrap();
    assert!(
        (1..=65_536).contains(&capacity),
        "fixture requires a bounded small local send buffer"
    );
    let (owned, mut peer) = payload();
    let mut send = DescriptorSend::new(&vec![0x5a; MAX_METADATA], owned).unwrap();

    // Deliberately OVER-LIMIT internal stimulus: Linux's minimum AF_UNIX send
    // buffer can hold every legal frame, so tuning it cannot guarantee a short
    // positive write for a public-constructor frame. Widen only this private
    // byte vector to exercise the real sendmsg offset branch deterministically.
    // Raw recvmsg below checks transport progress; DescriptorReceive never accepts
    // this vector and no protocol-size acceptance claim is made by this test.
    let length = (capacity * 4 + 64).max(MAX_METADATA * 4);
    send.bytes.resize(length, 0xa7);
    let expected = send.bytes.clone();
    let started = Instant::now();
    assert!(!send_once(&mut send, &writer).unwrap());
    assert!(send.bytes_delivered() > 0 && send.bytes_delivered() < expected.len());
    let first_offset = send.bytes_delivered();
    let mut blocked = false;
    for _ in 0..32 {
        let before = send.bytes_delivered();
        match send_once(&mut send, &writer) {
            Ok(done) => {
                assert!(
                    !done,
                    "undrained small buffer cannot contain widened stimulus"
                );
                assert!(send.bytes_delivered() > before);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert_eq!(send.bytes_delivered(), before);
                blocked = true;
                break;
            }
            Err(error) => panic!("unexpected sender error: {error}"),
        }
    }
    assert!(blocked, "fixture must reach real nonblocking backpressure");
    assert!(send.bytes_delivered() >= first_offset);

    let mut actual = Vec::new();
    let mut transferred = Vec::new();
    for _ in 0..MAX_TURNS {
        assert!(
            started.elapsed() < DEADLINE,
            "bounded partial-send drain deadline"
        );
        match raw_chunk(&reader) {
            Ok((bytes, rights)) => {
                assert!(!bytes.is_empty());
                assert_eq!(
                    rights.len(),
                    usize::from(actual.is_empty()),
                    "rights must appear on exactly the first positive read"
                );
                actual.extend(bytes);
                transferred.extend(rights);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => panic!("unexpected receiver error: {error}"),
        }
        match send_once(&mut send, &writer) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("unexpected sender progress error: {error}"),
        }
        if actual.len() == expected.len() {
            break;
        }
    }
    assert_eq!(actual, expected);
    assert_eq!(send.bytes_delivered(), expected.len());
    assert_eq!(transferred.len(), 1);
    for _ in 0..3 {
        assert!(send_once(&mut send, &writer).unwrap());
    }
    assert_eq!(
        raw_chunk(&reader).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(send);
    assert_open(&mut peer); // The one received FD still owns the payload endpoint.
    drop(transferred);
    assert_closed(&mut peer);
}

#[test]
fn legal_frame_one_byte_reads_preserve_header_metadata_and_descriptor_ownership() {
    let (writer, reader) = pair();
    let (owned, mut peer) = payload();
    let wire = frame(b"legal-fragmented-metadata");
    let mut receive = DescriptorReceive::default();
    assert_eq!(
        receive_once(&mut receive, &reader).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    send_piece(&writer, &wire[..1], &[owned]);
    assert!(!receive_once(&mut receive, &reader).unwrap());
    assert_eq!(receive.header_read, 1);
    assert_open(&mut peer);
    for (index, byte) in wire.iter().enumerate().skip(1) {
        let header_before = receive.header_read;
        let metadata_before = receive.metadata_read;
        assert_eq!(
            receive_once(&mut receive, &reader).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(receive.header_read, header_before);
        assert_eq!(receive.metadata_read, metadata_before);
        send_piece(&writer, &[*byte], &[]);
        assert_eq!(
            receive_once(&mut receive, &reader).unwrap(),
            index + 1 == wire.len()
        );
    }
    let received = receive.into_frame().unwrap();
    assert_eq!(received.metadata, b"legal-fragmented-metadata");
    assert_open(&mut peer);
    drop(received);
    assert_closed(&mut peer);
}

fn reject_first_control_count(count: usize) {
    let (writer, reader) = pair();
    let (rights, mut peers): (Vec<_>, Vec<_>) = (0..count).map(|_| payload()).unzip();
    send_piece(&writer, &frame(b"x"), &rights);
    drop(rights);
    let mut receive = DescriptorReceive::default();
    assert_eq!(
        receive_once(&mut receive, &reader).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_poisoned(&mut receive, &reader);
    for peer in &mut peers {
        assert_closed(peer);
    }
}

#[test]
fn exactly_two_received_descriptors_are_rejected_and_both_close() {
    reject_first_control_count(2);
}

#[test]
fn truncated_control_closes_delivered_and_kernel_discarded_excess_descriptors() {
    // The production receiver's entire control buffer is smaller than the FD
    // payload alone. Linux must truncate SCM_RIGHTS here, not merely return two
    // descriptors. EOF checks cover every endpoint, including the truncated tail.
    assert!(MAX_RIGHTS * std::mem::size_of::<OwnedFd>() > rustix::cmsg_space!(ScmRights(2)));
    reject_first_control_count(MAX_RIGHTS);
}

#[test]
fn later_ancillary_data_closes_both_retained_and_new_descriptors() {
    let (writer, reader) = pair();
    let wire = frame(b"x");
    let (first, mut first_peer) = payload();
    let (second, mut second_peer) = payload();
    let mut receive = DescriptorReceive::default();
    send_piece(&writer, &wire[..1], &[first]);
    assert!(!receive_once(&mut receive, &reader).unwrap());
    assert_open(&mut first_peer);
    send_piece(&writer, &wire[1..2], &[second]);
    assert_eq!(
        receive_once(&mut receive, &reader).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_poisoned(&mut receive, &reader);
    assert_closed(&mut first_peer);
    assert_closed(&mut second_peer);
}

#[test]
fn malformed_header_and_metadata_lengths_close_a_previously_received_descriptor() {
    let valid: [u8; HEADER] = frame(b"x")[..HEADER].try_into().unwrap();
    let mut magic = valid;
    magic[0] = b'X';
    let mut version = valid;
    version[4] = 2;
    let mut reserved = valid;
    reserved[5] = 1;
    let mut empty = valid;
    empty[6..8].copy_from_slice(&0_u16.to_be_bytes());
    let mut excessive = valid;
    excessive[6..8].copy_from_slice(&((MAX_METADATA + 1) as u16).to_be_bytes());
    for header in [magic, version, reserved, empty, excessive] {
        let (writer, reader) = pair();
        let (owned, mut peer) = payload();
        let mut receive = DescriptorReceive::default();
        send_piece(&writer, &header[..1], &[owned]);
        assert!(!receive_once(&mut receive, &reader).unwrap());
        assert_open(&mut peer);
        send_piece(&writer, &header[1..], &[]);
        assert_eq!(
            receive_once(&mut receive, &reader).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_poisoned(&mut receive, &reader);
        assert_closed(&mut peer);
    }
}

#[test]
fn eof_in_metadata_closes_retained_descriptor_and_poisoned_state_stays_closed() {
    let (writer, reader) = pair();
    let (owned, mut peer) = payload();
    let wire = frame(b"three");
    send_piece(&writer, &wire[..HEADER + 1], &[owned]);
    drop(writer);
    let mut receive = DescriptorReceive::default();
    assert!(!receive_once(&mut receive, &reader).unwrap());
    assert!(!receive_once(&mut receive, &reader).unwrap());
    assert_eq!(receive.metadata_read, 1);
    assert_open(&mut peer);
    assert_eq!(
        receive_once(&mut receive, &reader).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_poisoned(&mut receive, &reader);
    assert_closed(&mut peer);
}

#[test]
fn abandoning_or_consuming_an_incomplete_receiver_closes_its_descriptor() {
    for consume in [false, true] {
        let (writer, reader) = pair();
        let (owned, mut peer) = payload();
        send_piece(&writer, b"C", &[owned]);
        let mut receive = DescriptorReceive::default();
        assert!(!receive_once(&mut receive, &reader).unwrap());
        assert_open(&mut peer);
        if consume {
            assert!(receive.into_frame().is_err());
        } else {
            drop(receive);
        }
        // Abandoning a partial frame closes its transport; there is no restart
        // or receiver replacement on a stream whose frame prefix was consumed.
        drop(reader);
        drop(writer);
        assert_closed(&mut peer);
    }
}
