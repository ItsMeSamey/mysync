//! Bounded VPN-only peer payload framing. Negotiation and authorization live in
//! CenteralService; this codec alone never authorizes a peer or session.
#![forbid(unsafe_code)]
use centeral_sdk::protocol::validate_app_id;
const MAGIC: &[u8; 6] = b"CVPD\x01\x00";
const MAX_APP_ID: usize = 1024;
const MAX_SESSION_ID: usize = 256;
const MAX_PACKET: usize = 9008;
pub(super) const MAX_FRAME: usize = 12 + MAX_APP_ID + MAX_SESSION_ID + MAX_PACKET;
pub(super) fn recognized(bytes: &[u8]) -> bool {
    bytes.starts_with(b"CVPD")
}
fn ids(app: &str, session: &str) -> bool {
    validate_app_id(app) && !session.is_empty() && session.len() <= MAX_SESSION_ID
}
fn packet(payload: &[u8]) -> bool {
    payload.len() >= 8
        && payload.len() <= MAX_PACKET
        && &payload[..6] == b"CVPN\x01\x00"
        && usize::from(u16::from_be_bytes([payload[6], payload[7]])) == payload.len() - 8
}
pub(super) fn encode(app: &str, session: &str, payload: &[u8]) -> Result<Vec<u8>, String> {
    if !ids(app, session) || !packet(payload) {
        return Err("Invalid binary VPN peer payload".into());
    }
    let mut bytes = Vec::with_capacity(12 + app.len() + session.len() + payload.len());
    bytes.extend_from_slice(MAGIC);
    for length in [app.len(), session.len(), payload.len()] {
        bytes.extend_from_slice(&(length as u16).to_be_bytes());
    }
    bytes.extend_from_slice(app.as_bytes());
    bytes.extend_from_slice(session.as_bytes());
    bytes.extend_from_slice(payload);
    Ok(bytes)
}
pub(super) fn decode(bytes: &[u8]) -> Result<(&str, &str, &[u8]), String> {
    if bytes.len() < 12 || bytes.len() > MAX_FRAME || &bytes[..6] != MAGIC {
        return Err("Unsupported binary VPN peer frame".into());
    }
    let app = usize::from(u16::from_be_bytes([bytes[6], bytes[7]]));
    let session = usize::from(u16::from_be_bytes([bytes[8], bytes[9]]));
    let size = usize::from(u16::from_be_bytes([bytes[10], bytes[11]]));
    if app > MAX_APP_ID
        || session > MAX_SESSION_ID
        || size > MAX_PACKET
        || 12 + app + session + size != bytes.len()
    {
        return Err("Invalid binary VPN peer lengths".into());
    }
    let app_id = std::str::from_utf8(&bytes[12..12 + app])
        .map_err(|_| "Invalid binary VPN app identifier")?;
    let session_id = std::str::from_utf8(&bytes[12 + app..12 + app + session])
        .map_err(|_| "Invalid binary VPN session identifier")?;
    let payload = &bytes[12 + app + session..];
    if !ids(app_id, session_id) || !packet(payload) {
        return Err("Invalid binary VPN peer binding".into());
    }
    Ok((app_id, session_id, payload))
}

impl super::CenteralService {
    fn vpn_packet_generation(&self, peer: [u8; 32]) -> Option<u64> {
        if !self.peer_has_account_proof(peer) {
            return None;
        }
        let (generation, supported) = self.vpn_packet_capabilities.observed(&peer)?;
        (supported
            && self
                .network
                .as_ref()
                .is_some_and(|network| network.is_current_generation(&peer, generation)))
        .then_some(generation)
    }
    pub(super) async fn vpn_packet_lane_admission(
        &self,
        app: &str,
        session_id: &str,
    ) -> Result<(), String> {
        {
            let state = self.state.lock().await;
            let session = state
                .sessions
                .iter()
                .find(|s| s.id == session_id && s.owner_app == app)
                .ok_or("VPN session is absent")?;
            if session.protocol != centeral_sdk::vpn::PROTOCOL
                || session.transport != super::SessionTransport::Datagram
                || session.status != super::SessionStatus::Open
            {
                return Err("VPN session is not open".into());
            }
        }
        let peers = self.resolve_open_session_peers(session_id).await;
        if peers.len() != 1 || self.vpn_packet_generation(peers[0]).is_none() {
            return Err(
                "The exact VPN peer has not negotiated binary packets on this transport generation"
                    .into(),
            );
        }
        Ok(())
    }
    pub(super) async fn handle_vpn_packet_binary(
        &self,
        peer: [u8; 32],
        generation: u64,
        bytes: &[u8],
    ) {
        if !self.vpn_packet_capabilities.supports(&peer, generation)
            || !self
                .network
                .as_ref()
                .is_some_and(|network| network.is_current_generation(&peer, generation))
            || !self.peer_has_account_proof(peer)
        {
            return;
        }
        let Ok((app, session, payload)) = decode(bytes) else {
            return;
        };
        {
            let state = self.state.lock().await;
            if !state.sessions.iter().any(|s| {
                s.id == session
                    && s.owner_app == app
                    && s.protocol == centeral_sdk::vpn::PROTOCOL
                    && s.transport == super::SessionTransport::Datagram
            }) {
                return;
            }
        }
        // Existing trusted-peer, exact route, Open state and VPN authority checks remain
        // in the original handler. Binary framing grants none of those permissions.
        self.handle_peer_frame(
            peer,
            super::PeerFrame::SessionPayload {
                app_id: app.into(),
                session_id: session.into(),
                payload: payload.to_vec(),
                datagram: true,
            },
        )
        .await;
    }
    pub(super) async fn try_send_vpn_packet_binary(
        &self,
        app: &str,
        session: &str,
        payload: &[u8],
        peers: &[[u8; 32]],
        required: bool,
    ) -> Option<Result<(), String>> {
        let bindings: Option<Vec<_>> = peers
            .iter()
            .map(|peer| {
                self.vpn_packet_generation(*peer)
                    .map(|generation| (*peer, generation))
            })
            .collect();
        let Some(bindings) = bindings.filter(|peers| !peers.is_empty()) else {
            return required.then(|| {
                Err("VPN binary capability was not negotiated or its transport changed".into())
            });
        };
        let Some(size) = 12usize
            .checked_add(app.len())
            .and_then(|n| n.checked_add(session.len()))
            .and_then(|n| n.checked_add(payload.len()))
        else {
            return Some(Err("Binary VPN peer frame length overflow".into()));
        };
        if size > MAX_FRAME {
            return Some(Err("Binary VPN peer frame exceeds limit".into()));
        }
        let permit = match self
            .peer_frame_serialization_bytes
            .clone()
            .acquire_many_owned(size as u32)
            .await
        {
            Ok(p) => p,
            Err(_) => return Some(Err("Peer byte budget is closed".into())),
        };
        let bytes = match encode(app, session, payload) {
            Ok(b) => std::sync::Arc::<[u8]>::from(b),
            Err(e) => return Some(Err(e)),
        };
        let Some(network) = &self.network else {
            return Some(Err("VPN network stopped".into()));
        };
        for (peer, generation) in bindings {
            // Exact generation admission prevents capability reuse on a replacement stream.
            if let Err(error) = network
                .send_shared_on_generation(peer, generation, bytes.clone())
                .await
            {
                return Some(Err(error));
            }
        }
        drop(permit);
        Some(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn datagram() -> Vec<u8> {
        let mut b = b"CVPN\x01\x00\x00\x04".to_vec();
        b.extend([0, 255, 128, 7]);
        b
    }
    #[test]
    fn binary_roundtrip_preserves_exact_identifiers_and_non_text_bytes() {
        let packet = datagram();
        let bytes = encode("owned.app", "session-1", &packet).unwrap();
        let (app, session, decoded) = decode(&bytes).unwrap();
        assert_eq!(app, "owned.app");
        assert_eq!(session, "session-1");
        assert_eq!(decoded, packet);
        assert!(!bytes.starts_with(b"{"));
    }
    #[test]
    fn malformed_version_length_and_trailing_data_are_not_legacy_json() {
        let original = encode("owned.app", "session-1", &datagram()).unwrap();
        let mut bad = original.clone();
        bad[4] = 2;
        assert!(recognized(&bad));
        assert!(decode(&bad).is_err());
        let mut bad = original.clone();
        bad.push(1);
        assert!(decode(&bad).is_err());
        let mut bad = original;
        bad[6] = 255;
        assert!(decode(&bad).is_err());
    }
    #[test]
    fn bounds_and_non_vpn_payloads_are_rejected() {
        assert!(encode("owned.app", "session-1", b"CVPC\x01{}").is_err());
        assert!(encode("owned.app", &"s".repeat(257), &datagram()).is_err());
        assert!(encode("", "session-1", &datagram()).is_err());
        assert!(encode(&"a".repeat(1025), "session-1", &datagram()).is_err());
    }
    #[test]
    fn opaque_app_identifiers_keep_the_existing_public_limits() {
        for app in ["owned app/one".to_owned(), "a".repeat(1024)] {
            let bytes = encode(&app, "session-1", &datagram()).unwrap();
            assert_eq!(decode(&bytes).unwrap().0, app);
        }
    }
}
