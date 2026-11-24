//! Owned in-memory framing only; no helper launch, namespace, endpoint or native operation.
use super::*;
use std::time::Duration;

fn heartbeat(sequence: u64) -> Frame {
    Frame::Heartbeat {
        binding: super::super::protocol::Binding {
            allocation: [7; 16],
            provider_instance: [8; 16],
            session: "owned".into(),
            generation: 1,
        },
        sequence,
    }
}

#[tokio::test]
async fn fragmented_header_and_payload_survive_cancel_without_losing_next_frame() {
    let first = heartbeat(1);
    let second = heartbeat(2);
    let encoded = first.encode(Side::Provider).unwrap();
    let next = second.encode(Side::Provider).unwrap();
    let (mut input, mut output) = tokio::io::duplex(MAX_FRAME * 2);
    let mut reader = ReceiveState::new(Side::Provider);
    output.write_all(&encoded[..3]).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(1), reader.read(&mut input))
            .await
            .is_err()
    );
    output.write_all(&encoded[3..11]).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(1), reader.read(&mut input))
            .await
            .is_err()
    );
    output.write_all(&encoded[11..]).await.unwrap();
    output.write_all(&next).await.unwrap();
    assert_eq!(reader.read(&mut input).await.unwrap(), Some(first));
    assert_eq!(reader.read(&mut input).await.unwrap(), Some(second));
    output.shutdown().await.unwrap();
    assert_eq!(reader.read(&mut input).await.unwrap(), None);
}

#[tokio::test]
async fn partial_write_retains_original_frame_and_rejects_replacement_until_flushed() {
    let first = heartbeat(1);
    let second = heartbeat(2);
    let encoded = first.encode(Side::Provider).unwrap();
    let (mut input, mut output) = tokio::io::duplex(5);
    let mut sender = SendState::new(Side::Provider);
    sender.begin(&first).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(1), sender.flush(&mut output))
            .await
            .is_err()
    );
    assert!(sender.begin(&second).is_err());
    let mut observed = vec![0; encoded.len()];
    let (flushed, read) = tokio::join!(sender.flush(&mut output), input.read_exact(&mut observed));
    flushed.unwrap();
    read.unwrap();
    assert_eq!(observed, encoded);
    sender.begin(&second).unwrap();
    let encoded = second.encode(Side::Provider).unwrap();
    let mut observed = vec![0; encoded.len()];
    let (flushed, read) = tokio::join!(sender.flush(&mut output), input.read_exact(&mut observed));
    flushed.unwrap();
    read.unwrap();
    assert_eq!(observed, encoded);
}

#[tokio::test]
async fn oversized_header_and_partial_eof_are_terminal_not_empty_success() {
    let (mut input, mut output) = tokio::io::duplex(32);
    let mut header = Vec::from(MAGIC);
    header.extend_from_slice(&((MAX_FRAME + 1) as u32).to_be_bytes());
    output.write_all(&header).await.unwrap();
    let mut reader = ReceiveState::new(Side::Provider);
    assert_eq!(
        reader.read(&mut input).await.unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(reader.read(&mut input).await.is_err());
    let (mut input, mut output) = tokio::io::duplex(32);
    output.write_all(&MAGIC[..2]).await.unwrap();
    output.shutdown().await.unwrap();
    let mut reader = ReceiveState::new(Side::Provider);
    assert_eq!(
        reader.read(&mut input).await.unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert!(reader.read(&mut input).await.is_err());
}

#[test]
fn different_family_direction_unknown_fields_and_zero_identity_are_rejected() {
    let frame = heartbeat(1);
    let encoded = frame.encode(Side::Provider).unwrap();
    assert!(frame.encode(Side::Helper).is_err());
    assert!(Frame::decode(&encoded[8..], Side::Helper).is_err());
    let mut payload = serde_json::to_value(&frame).unwrap();
    payload["default_route"] = serde_json::json!(true);
    assert!(Frame::decode(&serde_json::to_vec(&payload).unwrap(), Side::Provider).is_err());
    assert!(heartbeat(0).encode(Side::Provider).is_err());
    payload.as_object_mut().unwrap().remove("default_route");
    payload["binding"]["generation"] = serde_json::json!(0);
    assert!(Frame::decode(&serde_json::to_vec(&payload).unwrap(), Side::Provider).is_err());
}
#[tokio::test]
async fn endpoint_magic_is_not_accepted_by_subnet_channel() {
    let (mut input, mut output) = tokio::io::duplex(32);
    output.write_all(b"CMH1\0\0\0\x01").await.unwrap();
    let mut reader = ReceiveState::new(Side::Provider);
    assert!(reader.read(&mut input).await.is_err());
}
