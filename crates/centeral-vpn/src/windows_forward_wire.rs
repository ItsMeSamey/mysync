//! Binary packet exchanges on the original authenticated Windows helper pipe.
#![forbid(unsafe_code)]
use centeral_sdk::{
    vpn::{ClientConfiguration, PacketDirection},
    vpn_packet_lane::{MAX_DATAGRAM_BYTES, MAX_PACKETS},
};
use std::{io, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const IO_WAIT: Duration = Duration::from_secs(3);
const MAGIC: &[u8; 5] = b"CVWF\x01";
const HEADER: usize = 18;

#[derive(Debug, PartialEq, Eq)]
pub enum Batch {
    Deliver {
        ticket: u64,
        packets: Vec<Vec<u8>>,
    },
    Collect {
        ticket: u64,
        packets: Vec<Vec<u8>>,
        dropped: u16,
    },
    Stop {
        ticket: u64,
    },
    Stopped {
        ticket: u64,
    },
}

fn bad() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "original Windows forwarding frame rejected",
    )
}

impl Batch {
    fn parts(&self) -> (u8, u64, &[Vec<u8>], u16) {
        static EMPTY: [Vec<u8>; 0] = [];
        match self {
            Self::Deliver { ticket, packets } => (1, *ticket, packets, 0),
            Self::Collect {
                ticket,
                packets,
                dropped,
            } => (2, *ticket, packets, *dropped),
            Self::Stop { ticket } => (3, *ticket, &EMPTY, 0),
            Self::Stopped { ticket } => (4, *ticket, &EMPTY, 0),
        }
    }
}

pub async fn write_batch(output: &mut (impl AsyncWrite + Unpin), batch: &Batch) -> io::Result<()> {
    let (kind, ticket, packets, dropped) = batch.parts();
    if ticket == 0
        || packets.len() > MAX_PACKETS
        || usize::from(dropped) > 2 * MAX_PACKETS
        || packets
            .iter()
            .any(|p| p.len() < 8 || p.len() > MAX_DATAGRAM_BYTES)
    {
        return Err(bad());
    }
    let mut frame = Vec::with_capacity(HEADER + packets.iter().map(|p| p.len() + 2).sum::<usize>());
    frame.extend_from_slice(MAGIC);
    frame.push(kind);
    frame.extend_from_slice(&ticket.to_be_bytes());
    frame.extend_from_slice(&(packets.len() as u16).to_be_bytes());
    frame.extend_from_slice(&dropped.to_be_bytes());
    for packet in packets {
        frame.extend_from_slice(&(packet.len() as u16).to_be_bytes());
        frame.extend_from_slice(packet);
    }
    output.write_all(&frame).await?;
    output.flush().await
}

pub async fn read_batch(input: &mut (impl AsyncRead + Unpin)) -> io::Result<Batch> {
    let mut header = [0; HEADER];
    input.read_exact(&mut header).await?;
    if &header[..5] != MAGIC {
        return Err(bad());
    }
    let kind = header[5];
    let ticket = u64::from_be_bytes(header[6..14].try_into().unwrap());
    let count = usize::from(u16::from_be_bytes(header[14..16].try_into().unwrap()));
    let dropped = u16::from_be_bytes(header[16..18].try_into().unwrap());
    if ticket == 0
        || count > MAX_PACKETS
        || usize::from(dropped) > 2 * MAX_PACKETS
        || !matches!(kind, 1..=4)
        || (kind != 2 && dropped != 0)
        || (kind >= 3 && count != 0)
    {
        return Err(bad());
    }
    let mut packets = Vec::with_capacity(count);
    for _ in 0..count {
        let n = usize::from(input.read_u16().await?);
        if !(8..=MAX_DATAGRAM_BYTES).contains(&n) {
            return Err(bad());
        }
        let mut packet = vec![0; n];
        input.read_exact(&mut packet).await?;
        packets.push(packet);
    }
    Ok(match kind {
        1 => Batch::Deliver { ticket, packets },
        2 => Batch::Collect {
            ticket,
            packets,
            dropped,
        },
        3 => Batch::Stop { ticket },
        4 => Batch::Stopped { ticket },
        _ => unreachable!(),
    })
}

pub fn datagram<'a>(
    configuration: &ClientConfiguration,
    bytes: &'a [u8],
    direction: PacketDirection,
) -> io::Result<&'a [u8]> {
    if bytes.len() < 8
        || &bytes[..6] != b"CVPN\x01\x00"
        || usize::from(u16::from_be_bytes([bytes[6], bytes[7]])) != bytes.len() - 8
    {
        return Err(bad());
    }
    configuration
        .network
        .validate_packet_policy(&bytes[8..], direction, configuration.access)
        .map_err(|_| bad())?;
    Ok(&bytes[8..])
}

pub(crate) enum NativeRead {
    Packet(usize),
    Empty,
    Discarded,
}

pub(crate) trait PacketDevice {
    fn has_forwarding_consent(&self) -> bool;
    fn active(&self) -> bool;
    fn receive(&mut self, buffer: &mut [u8]) -> io::Result<NativeRead>;
    fn send(&mut self, packet: &[u8]) -> io::Result<bool>;
    fn stop(&mut self) -> io::Result<()>;
}

pub(crate) async fn serve_helper(
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    configuration: &ClientConfiguration,
    device: &mut (impl PacketDevice + ?Sized),
    peer: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let result = serve_helper_inner(input, output, configuration, device, peer).await;
    if result.is_err() {
        let _ = device.stop();
    }
    result
}

async fn serve_helper_inner(
    input: &mut (impl AsyncRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    configuration: &ClientConfiguration,
    device: &mut (impl PacketDevice + ?Sized),
    peer: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let mut next = 1u64;
    loop {
        // Timer or transport failure retires this packet stream permanently.
        // A healthy idle reader cannot be abandoned and reused for control.
        let frame = tokio::time::timeout(IO_WAIT * 3, read_batch(input))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
        peer()?;
        match frame {
            Batch::Stop { ticket } if ticket == next => {
                device.stop()?;
                return tokio::time::timeout(
                    IO_WAIT,
                    write_batch(output, &Batch::Stopped { ticket }),
                )
                .await
                .map_err(|_| io::ErrorKind::TimedOut)?;
            }
            Batch::Deliver { ticket, packets } if ticket == next => {
                // Validate the entire incoming batch before admitting any native send.
                let payloads = packets
                    .iter()
                    .map(|bytes| datagram(configuration, bytes, PacketDirection::ToClient))
                    .collect::<io::Result<Vec<_>>>()?;
                let mut dropped = 0;
                for packet in payloads {
                    peer()?;
                    if !device.active() || !device.send(packet)? {
                        dropped += 1;
                    }
                }
                let mut outgoing = Vec::new();
                let mut buffer = vec![0; usize::from(configuration.network.mtu)];
                for _ in 0..MAX_PACKETS {
                    peer()?;
                    if !device.active() {
                        break;
                    }
                    match device.receive(&mut buffer)? {
                        NativeRead::Packet(n) if (1..=buffer.len()).contains(&n) => {
                            let mut packet = b"CVPN\x01\x00".to_vec();
                            packet.extend_from_slice(&(n as u16).to_be_bytes());
                            packet.extend_from_slice(&buffer[..n]);
                            if datagram(configuration, &packet, PacketDirection::FromClient).is_ok()
                            {
                                outgoing.push(packet);
                            } else {
                                dropped += 1;
                            }
                        }
                        NativeRead::Packet(_) => return Err(bad()),
                        NativeRead::Empty => break,
                        NativeRead::Discarded => dropped += 1,
                    }
                }
                if !device.active() {
                    dropped += outgoing.len() as u16;
                    outgoing.clear();
                }
                peer()?;
                let reply = Batch::Collect {
                    ticket,
                    packets: outgoing,
                    dropped,
                };
                tokio::time::timeout(IO_WAIT, write_batch(output, &reply))
                    .await
                    .map_err(|_| io::ErrorKind::TimedOut)??;
                next = next.checked_add(1).ok_or_else(bad)?;
            }
            _ => return Err(bad()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::vpn::{ClientDnsPolicy, ExitDestinationPolicy, ExitNetwork};
    use tokio::io::{AsyncWriteExt, duplex};
    fn configuration() -> ClientConfiguration {
        ClientConfiguration {
            network: ExitNetwork {
                mtu: 1280,
                ipv4: "10.44.0.2".parse().unwrap(),
                ipv6: None,
                dns: vec!["1.1.1.1".parse().unwrap()],
                dns_service: None,
            },
            access: ExitDestinationPolicy::InternetOnly,
            expires_at_unix_seconds: 1,
            dns_policy: ClientDnsPolicy::ExitOnly,
        }
    }
    struct Device {
        stops: usize,
        packets: usize,
    }
    impl PacketDevice for Device {
        fn has_forwarding_consent(&self) -> bool {
            true
        }
        fn active(&self) -> bool {
            true
        }
        fn receive(&mut self, _: &mut [u8]) -> io::Result<NativeRead> {
            Ok(NativeRead::Empty)
        }
        fn send(&mut self, _: &[u8]) -> io::Result<bool> {
            self.packets += 1;
            Ok(true)
        }
        fn stop(&mut self) -> io::Result<()> {
            self.stops += 1;
            Ok(())
        }
    }
    #[tokio::test]
    async fn split_or_malformed_frame_stops_original_without_reply() {
        for fragment in [
            b"CVWF\x01\x01\x00".as_slice(),
            b"WRONG\x01\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00".as_slice(),
        ] {
            let (helper, mut provider) = duplex(16);
            let (mut read, mut write) = tokio::io::split(helper);
            let mut device = Device {
                stops: 0,
                packets: 0,
            };
            let configuration = configuration();
            let helper = async {
                let result = serve_helper(
                    &mut read,
                    &mut write,
                    &configuration,
                    &mut device,
                    || Ok(()),
                )
                .await;
                drop(read);
                drop(write);
                result
            };
            let peer = async {
                for byte in fragment {
                    provider.write_all(&[*byte]).await.unwrap();
                }
                provider.shutdown().await.unwrap();
                assert_eq!(
                    read_batch(&mut provider).await.unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof
                );
            };
            let (result, ()) = tokio::join!(helper, peer);
            assert!(result.is_err());
            assert_eq!((device.stops, device.packets), (1, 0));
        }
    }
    fn packet(from_client: bool, marker: u8) -> Vec<u8> {
        let (src, dst) = if from_client {
            ([10, 44, 0, 2], [8, 8, 8, 8])
        } else {
            ([8, 8, 8, 8], [10, 44, 0, 2])
        };
        let mut ip = vec![0; 29];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&29u16.to_be_bytes());
        ip[8] = 64;
        ip[9] = 17;
        ip[12..16].copy_from_slice(&src);
        ip[16..20].copy_from_slice(&dst);
        ip[20..22].copy_from_slice(&34343u16.to_be_bytes());
        ip[22..24].copy_from_slice(&443u16.to_be_bytes());
        ip[24..26].copy_from_slice(&9u16.to_be_bytes());
        ip[28] = marker;
        let mut sum: u32 = ip[..20]
            .chunks_exact(2)
            .map(|pair| u32::from(u16::from_be_bytes([pair[0], pair[1]])))
            .sum();
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        ip[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        let mut frame = b"CVPN\x01\x00".to_vec();
        frame.extend_from_slice(&29u16.to_be_bytes());
        frame.extend(ip);
        frame
    }
    struct Pair {
        outbound: Option<Vec<u8>>,
        inbound: Vec<Vec<u8>>,
        closed: bool,
    }
    impl PacketDevice for Pair {
        fn has_forwarding_consent(&self) -> bool {
            true
        }
        fn active(&self) -> bool {
            !self.closed
        }
        fn receive(&mut self, buffer: &mut [u8]) -> io::Result<NativeRead> {
            let Some(packet) = self.outbound.take() else {
                return Ok(NativeRead::Empty);
            };
            buffer[..packet.len()].copy_from_slice(&packet);
            Ok(NativeRead::Packet(packet.len()))
        }
        fn send(&mut self, packet: &[u8]) -> io::Result<bool> {
            self.inbound.push(packet.to_vec());
            Ok(true)
        }
        fn stop(&mut self) -> io::Result<()> {
            self.closed = true;
            Ok(())
        }
    }
    #[tokio::test]
    async fn exact_bidirectional_payloads_cross_original_helper_and_stop() {
        let (helper, mut provider) = duplex(3);
        let (mut read, mut write) = tokio::io::split(helper);
        let configuration = configuration();
        let outbound = packet(true, 0xaa);
        let inbound = packet(false, 0x51);
        let mut device = Pair {
            outbound: Some(outbound[8..].to_vec()),
            inbound: vec![],
            closed: false,
        };
        let worker = serve_helper(
            &mut read,
            &mut write,
            &configuration,
            &mut device,
            || Ok(()),
        );
        let counterpart = async {
            write_batch(
                &mut provider,
                &Batch::Deliver {
                    ticket: 1,
                    packets: vec![inbound.clone()],
                },
            )
            .await
            .unwrap();
            assert_eq!(
                read_batch(&mut provider).await.unwrap(),
                Batch::Collect {
                    ticket: 1,
                    packets: vec![outbound.clone()],
                    dropped: 0
                }
            );
            write_batch(&mut provider, &Batch::Stop { ticket: 2 })
                .await
                .unwrap();
            assert_eq!(
                read_batch(&mut provider).await.unwrap(),
                Batch::Stopped { ticket: 2 }
            );
        };
        let (result, ()) = tokio::join!(worker, counterpart);
        result.unwrap();
        assert_eq!(device.inbound, [inbound[8..].to_vec()]);
        assert!(device.closed);
    }
}
