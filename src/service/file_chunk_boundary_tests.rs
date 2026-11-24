//! Real SDK framing over the existing owned encrypted loopback fixture.
use super::*;
use centeral_sdk::file_transfer::{
    MAX_CHUNK_BYTES, PREFERRED_CHUNK_BYTES, PROTOCOL, TransferBinding, TransferFrame,
    TransferFrameDecoder, TransferOffer,
};
use centeral_sdk::file_transfer_storage::FileReceiver;
use centeral_sdk::protocol::{Event, SessionStatus, SessionTransport, Target};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

const APP: &str = "owned.file-chunk-boundary";

fn describe(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[derive(Default)]
struct Inbox {
    compact: bool,
    cursor: u64,
    pending: VecDeque<Event>,
}

impl Inbox {
    async fn next(&mut self, client: &Client) -> Result<Event, String> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Ok(event);
            }
            let timeout = Duration::from_millis(100);
            let events = if self.compact {
                client.wait_events_compact(self.cursor, 64, timeout).await
            } else {
                client.wait_events(self.cursor, 64, timeout).await
            };
            for record in events.map_err(describe)? {
                if record.sequence <= self.cursor {
                    return Err("event cursor did not advance".into());
                }
                self.cursor = record.sequence;
                self.pending.push_back(record.event);
            }
        }
    }

    async fn frame(
        &mut self,
        client: &Client,
        session: &str,
    ) -> Result<(TransferFrame, Vec<usize>), String> {
        let mut decoder = TransferFrameDecoder::default();
        let mut lengths = Vec::new();
        loop {
            match self.next(client).await? {
                Event::SessionData {
                    session_id,
                    payload,
                } if session_id == session => {
                    lengths.push(payload.len());
                    let mut frames = decoder.push(&payload).map_err(describe)?;
                    if !frames.is_empty() {
                        if frames.len() != 1 {
                            return Err("one SDK write unexpectedly decoded multiple frames".into());
                        }
                        decoder.finish().map_err(describe)?;
                        return Ok((frames.remove(0), lengths));
                    }
                }
                Event::SessionChanged(record)
                    if record.id == session && record.status != SessionStatus::Open =>
                {
                    return Err("session closed before complete frame delivery".into());
                }
                Event::SessionData { .. } => return Err("data from an unexpected session".into()),
                _ => {}
            }
        }
    }
}

async fn write(client: &Client, session: &str, frame: TransferFrame) -> Result<(), String> {
    client
        .session_write(session, frame.encode().map_err(describe)?)
        .await
        .map_err(describe)
}

async fn exercise(
    fixture: &mut OwnedGoodputPair,
    observed: &mut Vec<Vec<usize>>,
    app: &str,
    check_wire: bool,
) -> Result<(), String> {
    fixture.setup().await?;
    let sender = fixture.client(0, app).await?;
    let recipient = fixture.client(1, app).await?;
    let source = fixture.side(0)?;
    let destination = fixture.side(1)?;
    for client in [&sender, &recipient] {
        client
            .register_app("Owned file chunk boundary", vec![PROTOCOL.into()])
            .await
            .map_err(describe)?;
    }
    // The middle chunk exercises old senders. The first and final chunks exercise
    // the preferred full payload and a nonempty tail without changing receive limits.
    let sizes = [PREFERRED_CHUNK_BYTES, MAX_CHUNK_BYTES, 1];
    let content: Vec<u8> = (0..sizes.iter().sum::<usize>())
        .map(|index| (index % 251) as u8)
        .collect();
    let offer = TransferOffer::new(
        "boundary.bin".into(),
        content.len() as u64,
        hex::encode(Sha256::digest(&content)),
    )
    .map_err(describe)?;
    let session = sender
        .open_session(
            Target::AccountDevice {
                public_key: destination.account_id.clone(),
                device_id: destination.device_id.clone(),
            },
            PROTOCOL,
            SessionTransport::ReliableStream,
            offer.metadata().map_err(describe)?,
        )
        .await
        .map_err(describe)?;
    let mut outgoing = Inbox::default();
    let mut incoming = Inbox {
        compact: check_wire,
        ..Inbox::default()
    };
    loop {
        if let Event::SessionRequested(record) = incoming.next(&recipient).await? {
            if record.id != session.id
                || record.owner_app != app
                || record.protocol != PROTOCOL
                || record.transport != SessionTransport::ReliableStream
                || TransferOffer::from_metadata(&record.metadata).map_err(describe)? != offer
            {
                return Err("incoming offer binding differs".into());
            }
            break;
        }
    }
    recipient
        .accept_session(&session.id)
        .await
        .map_err(describe)?;
    loop {
        if let Event::SessionChanged(record) = outgoing.next(&sender).await?
            && record.id == session.id
        {
            match record.status {
                SessionStatus::Requested => continue,
                SessionStatus::Open => break,
                SessionStatus::Rejected | SessionStatus::Closed => {
                    return Err("session was not accepted".into());
                }
            }
        }
    }
    for (client, peer, initiated_by_local) in
        [(&sender, &destination, true), (&recipient, &source, false)]
    {
        let actual = client.session_peer(&session.id).await.map_err(describe)?;
        if actual.session_id != session.id
            || actual.account_public_key != peer.account_id
            || actual.device_id != peer.device_id
            || actual.initiated_by_local != initiated_by_local
        {
            return Err("authenticated session peer differs".into());
        }
    }
    let peer = recipient
        .session_peer(&session.id)
        .await
        .map_err(describe)?;
    let binding =
        TransferBinding::for_incoming_session(app.into(), destination.account_id, &peer, offer)
            .map_err(describe)?;
    let receive_root = fixture.root().join("received");
    std::fs::create_dir(&receive_root).map_err(describe)?;
    let mut receiver = FileReceiver::create(&receive_root, binding.clone()).map_err(describe)?;
    receiver.accept().map_err(describe)?;
    write(
        &recipient,
        &session.id,
        TransferFrame::Checkpoint { next_offset: 0 },
    )
    .await?;
    if outgoing.frame(&sender, &session.id).await?.0
        != (TransferFrame::Checkpoint { next_offset: 0 })
    {
        return Err("sender did not receive initial durable checkpoint".into());
    }
    if check_wire {
        let peer = fixture.swarms[1].local_public_key();
        let generation = fixture.swarms[2]
            .connection_generation(&peer)
            .ok_or("missing generation")?;
        *fixture.services[1].file_payload_capture.lock().unwrap() =
            Some(super::super::file_payload_wire::Capture {
                peer,
                generation,
                session: session.id.clone(),
                totals: [(0, 0); 2],
            });
    }
    let mut offset = 0usize;
    for (index, size) in sizes.into_iter().enumerate() {
        let frame = TransferFrame::Chunk {
            offset: offset as u64,
            bytes: content[offset..offset + size].to_vec(),
        };
        if check_wire && index == 0 {
            // A dispatch already pinned to an obsolete generation must fail even
            // with a live authorized route. Any fallback packet would precede the
            // real first chunk on the same reliable transport and fail the decoder.
            let peer = fixture.swarms[2].local_public_key();
            let generation = fixture.swarms[1]
                .connection_generation(&peer)
                .ok_or("missing generation")?;
            let obsolete = generation.checked_sub(1).ok_or("fixture generation zero")?;
            let result = fixture.services[0]
                .send_file_payload_chunks(
                    &fixture.swarms[1],
                    (peer, obsolete),
                    0,
                    &session.id,
                    &[0],
                )
                .await;
            if result.is_ok() {
                return Err("obsolete pinned file send emitted data or reported success".into());
            }
        }
        if check_wire && index == 1 {
            advertise_legacy_hello(fixture).await?;
            // An unsolicited compact packet after downgrade must not enter this open
            // session. The immediately following public write provides the FIFO barrier.
            let peer = fixture.swarms[2].local_public_key();
            let forged = super::super::file_payload_wire::encode(0, &session.id, &[0])
                .ok_or("raw test envelope")?;
            fixture.swarms[1].send(peer, forged).await?;
        }
        let before = if check_wire {
            Some(wire_counters(fixture)?)
        } else {
            None
        };
        write(&sender, &session.id, frame.clone()).await?;
        let (received, lengths) = incoming.frame(&recipient, &session.id).await?;
        if let Some(mut totals) = before {
            let encoded = frame.encode().map_err(describe)?;
            let chunks: Vec<_> = encoded.chunks(MAX_TUNNEL_STREAM_CHUNK).collect();
            let mut expected = 0;
            for chunk in &chunks {
                expected += if index == 0 {
                    super::super::file_payload_wire::size(&session.id, chunk).ok_or("raw size")?
                } else {
                    serialize_with_limit(
                        &SessionPayloadFrameRef {
                            frame: "session_payload",
                            app_id: app,
                            session_id: &session.id,
                            payload: chunk,
                            datagram: false,
                        },
                        crate::net::MAX_PEER_FRAME_SIZE,
                    )?
                    .len()
                };
            }
            let row = &mut totals[usize::from(index == 0)];
            row.0 += chunks.len();
            row.1 += expected;
            let after = wire_counters(fixture)?;
            if after != totals {
                return Err(format!(
                    "expected decoded frame/byte counts {totals:?}, observed {after:?}"
                ));
            }
        }
        let expected = match index {
            0 => vec![MAX_TUNNEL_STREAM_CHUNK],
            1 => vec![MAX_TUNNEL_STREAM_CHUNK, 17],
            _ => vec![18],
        };
        if received != frame || lengths != expected {
            return Err(format!(
                "actual remote fragment boundary differs: {lengths:?}"
            ));
        }
        observed.push(lengths);
        let TransferFrame::Chunk {
            offset: received_offset,
            bytes,
        } = received
        else {
            return Err("expected Chunk".into());
        };
        let next = receiver
            .write_chunk(received_offset, &bytes)
            .map_err(describe)?;
        offset += size;
        if next != offset as u64 {
            return Err("durable checkpoint differs".into());
        }
        if index == 0 {
            // Reopen from the actual non-aligned durable checkpoint, retaining the
            // exact offer/peer binding, before acknowledging those bytes.
            drop(receiver);
            receiver = FileReceiver::reopen(&receive_root, &binding).map_err(describe)?;
            if receiver.checkpoint().next_offset != next {
                return Err("reopened checkpoint differs".into());
            }
            if receiver.finish().is_ok() {
                return Err("incomplete file was verified".into());
            }
        }
        write(
            &recipient,
            &session.id,
            TransferFrame::Checkpoint { next_offset: next },
        )
        .await?;
        let (ack, _) = outgoing.frame(&sender, &session.id).await?;
        if ack
            != (TransferFrame::Checkpoint {
                next_offset: offset as u64,
            })
        {
            return Err("sender did not receive exact durable acknowledgment".into());
        }
    }
    write(&sender, &session.id, TransferFrame::Finish).await?;
    if incoming.frame(&recipient, &session.id).await?.0 != TransferFrame::Finish {
        return Err("expected Finish after final durable acknowledgment".into());
    }
    receiver.finish().map_err(describe)?;
    let committed = receiver.commit("boundary.bin").map_err(describe)?;
    if std::fs::read(&committed).map_err(describe)? != content {
        return Err("committed payload differs".into());
    }
    write(&recipient, &session.id, TransferFrame::Complete).await?;
    if outgoing.frame(&sender, &session.id).await?.0 != TransferFrame::Complete {
        return Err("sender did not receive committed completion".into());
    }
    sender.close_session(&session.id).await.map_err(describe)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned encrypted-loopback public SDK file boundary regression; coordinator dispatch only"]
async fn sdk_file_chunks_preserve_remote_boundaries_and_durable_content() {
    run_boundary_exercise(APP, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned authenticated loopback ordinary Send mixed-version wire regression"]
async fn builtin_file_send_negotiates_raw_and_retains_legacy_delivery() {
    run_boundary_exercise("com.smallthingz.centeral.files", true).await;
}

async fn run_boundary_exercise(app: &str, check_wire: bool) {
    let mut fixture = OwnedGoodputPair::new().expect("create retained owned fixture");
    eprintln!("owned file boundary fixture: {}", fixture.root().display());
    let mut observed = Vec::new();
    let exercise_error = match tokio::time::timeout(
        Duration::from_secs(120),
        exercise(&mut fixture, &mut observed, app, check_wire),
    )
    .await
    {
        Ok(result) => result.err(),
        Err(_) => Some("owned file boundary exercise timed out".into()),
    };
    let cleanup_error = match tokio::time::timeout(Duration::from_secs(45), fixture.cleanup()).await
    {
        Ok(result) => result.err(),
        Err(_) => Some("owned file boundary cleanup timed out; closure unproven".into()),
    };
    let remaining = fixture.owned_remaining();
    let passed = exercise_error.is_none() && cleanup_error.is_none() && remaining.is_empty();
    let receipt = serde_json::json!({"passed":passed, "remote_fragment_lengths":observed,
        "exercise_error":exercise_error, "cleanup_error":cleanup_error, "owned_remaining":remaining,
        "scope":"real SDK authenticated encrypted loopback; CTF1 boundaries, exact durable checkpoint reopen and committed bytes",
        "checked_negotiated_file_wire":check_wire, "throughput_claim":false, "physical_network_claim":false});
    let path = fixture.root().join("file-chunk-boundary-result.json");
    let saved = std::fs::write(&path, serde_json::to_vec_pretty(&receipt).unwrap());
    eprintln!("owned file boundary receipt: {}", path.display());
    assert!(saved.is_ok(), "receipt write failed: {saved:?}");
    assert!(
        passed,
        "file boundary exercise/cleanup failed; retained {}",
        path.display()
    );
}

fn wire_counters(fixture: &OwnedGoodputPair) -> Result<[(usize, usize); 2], String> {
    fixture.services[1]
        .file_payload_capture
        .lock()
        .unwrap()
        .as_ref()
        .map(|capture| capture.totals)
        .ok_or_else(|| "missing file receive capture".into())
}

async fn advertise_legacy_hello(fixture: &OwnedGoodputPair) -> Result<(), String> {
    let (seeds, _) = fixture
        .configuration_identities
        .ok_or("missing fixture identities")?;
    for index in 0..2 {
        let peer = fixture.swarms[2 - index].local_public_key();
        let generation = fixture.swarms[index + 1]
            .connection_generation(&peer)
            .ok_or("missing generation")?;
        if !fixture.services[index].file_payload_negotiated(&peer, generation) {
            // Both destinations must be checked before either old Hello becomes visible.
            return Err("upgraded fixture failed to negotiate file payloads".into());
        }
    }
    for (index, seed) in seeds.iter().enumerate() {
        let local = fixture.side(index)?;
        let peer = fixture.swarms[2 - index].local_public_key();
        let generation = fixture.swarms[index + 1]
            .connection_generation(&peer)
            .ok_or("missing generation")?;
        let signature = SigningKey::from_bytes(seed).sign(&account_hello_bytes(
            &local.account_id,
            &local.device_id,
            "legacy fixture",
            "linux",
        ));
        // Emit actual old Hello JSON on the authenticated transport, omitting the new field.
        let hello = serde_json::json!({"frame":"account_hello", "stream_control_v1":true,
            "tcp_stream_v2":true, "tcp_payload_v1":true, "tcp_window_v1":true, "vpn_packet_v1":true,
            "managed_folder_run_v1":true, "completed_folder_view_v1":true,
            "account_public_key":local.account_id, "device_id":local.device_id,
            "device_name":"legacy fixture", "platform":"linux", "signature":hex::encode(signature.to_bytes())});
        let bytes = serde_json::to_vec(&hello).map_err(describe)?;
        fixture.swarms[index + 1]
            .send_shared_on_generation(peer, generation, bytes.into())
            .await?;
    }
    for index in 0..2 {
        let peer = fixture.swarms[2 - index].local_public_key();
        let generation = fixture.swarms[index + 1]
            .connection_generation(&peer)
            .ok_or("missing generation")?;
        while fixture.services[index]
            .file_payload_received_hello
            .observed(&peer)
            != Some((generation, false))
        {
            fixture.check_drivers()?;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    Ok(())
}
