use peeroxide_dht::hyperdht_messages::*;
use peeroxide_dht::{messages, protomux};

fn next_u64(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[test]
fn network_decoders_do_not_panic_on_garbage_or_truncation() {
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut cases = Vec::new();

    for len in 0..=192usize {
        let mut buf = vec![0u8; len];
        for byte in &mut buf {
            *byte = next_u64(&mut rng) as u8;
        }
        cases.push(buf);
    }

    for _ in 0..2048 {
        let len = (next_u64(&mut rng) as usize) % 512;
        let mut buf = vec![0u8; len];
        for byte in &mut buf {
            *byte = next_u64(&mut rng) as u8;
        }
        cases.push(buf);
    }

    for buf in &cases {
        let result = std::panic::catch_unwind(|| {
            let _ = messages::decode_message(buf);
            let _ = decode_hyper_peer_from_bytes(buf);
            let _ = decode_announce_from_bytes(buf);
            let _ = decode_lookup_raw_reply_from_bytes(buf);
            let _ = decode_mutable_put_request_from_bytes(buf);
            let _ = decode_mutable_get_response_from_bytes(buf);
            let _ = decode_mutable_signable_from_bytes(buf);
            let _ = decode_plugin_request_from_bytes(buf);
            let _ = decode_handshake_from_bytes(buf);
            let _ = decode_holepunch_msg_from_bytes(buf);
            let _ = decode_noise_payload_from_bytes(buf);
            let _ = decode_holepunch_payload_from_bytes(buf);
            let _ = protomux::decode_frame(buf);
        });
        assert!(
            result.is_ok(),
            "decoder panic for {} bytes: {:02x?}",
            buf.len(),
            buf
        );
    }
}
