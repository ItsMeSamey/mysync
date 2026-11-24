//! The original Android packet owner retains the bounded in-process DNS frontend.
//! No OS sockets, descriptors, threads, resolver changes or replacement owner lookup.
use super::{Binding, Kind, Lease, Owner, Request, Result, lookup, parse};
use centeral_sdk::device_dns::{EndpointDns, Ingress};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::Ipv4Addr,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

pub(super) struct NativeDns {
    engine: EndpointDns,
    address: Ipv4Addr,
    began: Instant,
    stopped: bool,
}
impl NativeDns {
    fn stop(&mut self) {
        self.stopped = true;
        self.engine.stop();
    }
    fn now(&self) -> Result<u64> {
        let now = u64::try_from(self.began.elapsed().as_millis())
            .map_err(|_| "DNS clock exceeded its bound")?;
        if now > i64::MAX as u64 {
            return Err("DNS clock exceeded its bound".into());
        }
        Ok(now)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DnsRequest {
    binding: Binding,
    lease: String,
    kind: Kind,
    operation: Operation,
}
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    // Empty struct variants enforce deny_unknown_fields; unit variants ignore
    // leftover map entries in Serde's internally tagged representation.
    Configure {},
    Ingest { bytes: String },
    Query {},
    Answer { token: u64, bytes: String },
    Fail { token: u64 },
    Packet {},
    Stop {},
}
impl Operation {
    fn bytes(&self) -> Result<Option<Vec<u8>>> {
        let (encoded, limit) = match self {
            Self::Ingest { bytes } => (bytes, 1280),
            Self::Answer { bytes, .. } => (bytes, centeral_sdk::device_names::MAX_MESSAGE),
            _ => return Ok(None),
        };
        if encoded.len() > limit * 2
            || encoded.len() % 2 != 0
            || !encoded
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err("Invalid bounded DNS byte encoding".into());
        }
        hex::decode(encoded)
            .map(Some)
            .map_err(|_| "Invalid bounded DNS byte encoding".into())
    }
    fn validate_token(&self) -> Result<()> {
        if let Self::Answer { token, .. } | Self::Fail { token } = self
            && (*token == 0 || *token > i64::MAX as u64)
        {
            return Err("Invalid original DNS query token".into());
        }
        Ok(())
    }
}
fn active(owner: &Owner, epoch: u64) -> Result<()> {
    if !owner.active() || owner.stop_epoch.load(Ordering::Acquire) != epoch {
        return Err("Original Endpoint DNS owner is stopping".into());
    }
    Ok(())
}
fn same(saved: &super::Packets, request: &Request) -> Result<()> {
    if saved.token != request.lease || saved.lease.kind() != Kind::Endpoint {
        return Err("Original Endpoint DNS lease changed".into());
    }
    Ok(())
}

pub(super) fn stop_original(owner: &Owner) -> Result<()> {
    let mut packets = owner
        .packets
        .lock()
        .map_err(|_| "Original packet registry poisoned")?;
    if let Some(saved) = packets.as_mut() {
        saved.dns_stopped = true;
        if let Some(dns) = saved.dns.as_mut() {
            dns.stop();
        }
    }
    Ok(())
}

pub(super) fn exchange(raw: &str) -> Result<String> {
    let command: DnsRequest = parse(raw)?;
    if command.kind != Kind::Endpoint || !super::super::hex_id(&command.lease, 32) {
        return Err("DNS requires the original Endpoint packet lease".into());
    }
    command.operation.validate_token()?;
    let bytes = command.operation.bytes()?;
    let request = Request {
        binding: command.binding,
        lease: command.lease,
        kind: command.kind,
    };
    let (owner, lease) = lookup(&request)?;
    let Lease::Endpoint(lease) = lease else {
        return Err("DNS requires the original Endpoint packet lease".into());
    };
    if matches!(command.operation, Operation::Stop {}) {
        // Cleanup can operate on the exact retained original after retirement.
        let mut packets = owner
            .packets
            .lock()
            .map_err(|_| "Original packet registry poisoned")?;
        let saved = packets.as_mut().ok_or("Original packet lease missing")?;
        same(saved, &request)?;
        saved.dns_stopped = true;
        if let Some(dns) = &mut saved.dns {
            dns.stop();
        }
        return Ok(json!({"stopped":true}).to_string());
    }
    let epoch = owner.stop_epoch.load(Ordering::Acquire);
    active(&owner, epoch)?;
    let expected = {
        let packets = owner
            .packets
            .lock()
            .map_err(|_| "Original packet registry poisoned")?;
        let saved = packets.as_ref().ok_or("Original packet lease missing")?;
        same(saved, &request)?;
        if saved.dns_stopped {
            return Err("Original Endpoint DNS frontend is stopped".into());
        }
        if let Some(dns) = &saved.dns {
            if dns.stopped {
                return Err("Original Endpoint DNS frontend is stopped".into());
            }
            Some(dns.address)
        } else if matches!(command.operation, Operation::Configure {}) {
            None
        } else {
            return Err("Original Endpoint DNS frontend is not configured".into());
        }
    };
    // No registry mutex spans an await. Full-table authority is checked for the
    // exact original address on every operation, never silently relocated.
    let address = owner.runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), lease.name_address(expected))
            .await
            .map_err(|_| "Original DNS address validation did not complete in time".to_string())?
    })?;
    active(&owner, epoch)?;
    let mut packets = owner
        .packets
        .lock()
        .map_err(|_| "Original packet registry poisoned")?;
    let saved = packets.as_mut().ok_or("Original packet lease missing")?;
    same(saved, &request)?;
    active(&owner, epoch)?;
    if saved.dns_stopped {
        return Err("Original Endpoint DNS frontend is stopped".into());
    }
    if saved
        .dns
        .as_ref()
        .is_some_and(|dns| dns.stopped || dns.address != address)
    {
        return Err("Original Endpoint DNS frontend changed".into());
    }
    if matches!(command.operation, Operation::Configure {}) {
        if saved.dns.is_none() {
            let plan = lease.plan();
            let occupied = std::iter::once(plan.local_address)
                .chain(plan.peer_addresses.iter().map(|(_, address)| *address))
                .collect::<Vec<_>>();
            // The full account-table check above supplies authority; the engine's
            // occupied list additionally validates its actual packet interface.
            let engine = EndpointDns::new(
                plan.local_address,
                address,
                &occupied,
                plan.mtu,
                rand::random::<u64>(),
                0,
            )
            .map_err(|_| "Original Endpoint DNS frontend configuration failed")?;
            saved.dns = Some(NativeDns {
                engine,
                address,
                began: Instant::now(),
                stopped: false,
            });
        }
        // Keep the original engine for cleanup if Stop raced construction, but
        // do not publish a successful configuration from the old Stop epoch.
        active(&owner, epoch)?;
        return Ok(json!({"address":address.to_string()}).to_string());
    }
    let dns = saved
        .dns
        .as_mut()
        .ok_or("Original Endpoint DNS frontend is not configured")?;
    let now = dns.now()?;
    let value: Value = match command.operation {
        Operation::Ingest { .. } => {
            let packet = bytes.as_deref().ok_or("DNS packet bytes missing")?;
            if packet.len() > usize::from(lease.plan().mtu) {
                return Err("DNS packet exceeds original MTU".into());
            }
            let disposition = match dns
                .engine
                .ingest(packet, now)
                .map_err(|_| "Original DNS packet was rejected")?
            {
                Ingress::NotDns => "not_dns",
                Ingress::Consumed => "consumed",
                Ingress::Backpressure => "backpressure",
            };
            json!({"disposition":disposition})
        }
        Operation::Query {} => match dns
            .engine
            .next_query(now)
            .map_err(|_| "Original DNS query poll failed")?
        {
            None => Value::Null,
            Some(query) => {
                if query.token == 0
                    || query.token > i64::MAX as u64
                    || query.bytes.len() > centeral_sdk::device_names::MAX_MESSAGE
                {
                    dns.stop();
                    return Err("Original DNS query exceeded its token or message bound".into());
                }
                json!({"token":query.token,"bytes":hex::encode(query.bytes)})
            }
        },
        Operation::Answer { token, .. } => {
            json!({"accepted": dns.engine.answer(token, bytes.as_deref().ok_or("DNS answer missing")?, now)
            .map_err(|_| "Original DNS answer was rejected")?})
        }
        Operation::Fail { token } => json!({"accepted": dns.engine.fail(token, now)
            .map_err(|_| "Original DNS failure settlement was rejected")?}),
        Operation::Packet {} => match dns
            .engine
            .poll_packet(now)
            .map_err(|_| "Original DNS packet poll failed")?
        {
            None => Value::Null,
            Some(packet) => {
                if packet.len() > usize::from(lease.plan().mtu) {
                    dns.stop();
                    return Err("Original DNS output exceeded MTU".into());
                }
                json!({"bytes":hex::encode(packet)})
            }
        },
        Operation::Configure {} | Operation::Stop {} => {
            return Err("DNS lifecycle operation cannot enter a packet exchange".into());
        }
    };
    // Returned bytes remain observations: the original Kotlin writer fences
    // actual TUN publication, including Stop racing after this final check.
    active(&owner, epoch)?;
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn envelope(operation: Value) -> String {
        json!({"binding":{"account":hex::encode([1;32]),"provider_generation":hex::encode([2;32]),
            "owner":hex::encode([3;16])},"lease":hex::encode([4;16]),"kind":"endpoint","operation":operation}).to_string()
    }
    #[test]
    fn dns_operation_rejects_extra_fields_and_untrusted_time() {
        for name in ["configure", "query", "packet", "stop"] {
            assert!(
                parse::<DnsRequest>(&envelope(json!({"op":name}))).is_ok(),
                "valid empty operation rejected: {name}"
            );
        }
        for op in [
            json!({"op":"configure","now_ms":123}),
            json!({"op":"stop","bytes":"00"}),
            json!({"op":"query","now_ms":123}),
            json!({"op":"packet","bytes":"00"}),
            json!({"op":"answer","token":1,"bytes":"00","network":"other"}),
            json!({"op":"replace"}),
        ] {
            let raw = envelope(op);
            assert!(
                parse::<DnsRequest>(&raw).is_err(),
                "unexpected DNS operation accepted: {raw}"
            );
        }
    }
    #[test]
    fn dns_operation_bounds_tokens_and_byte_copies_before_original_lookup() {
        for token in [0, i64::MAX as u64 + 1] {
            assert!(Operation::Fail { token }.validate_token().is_err());
        }
        for bytes in ["abc".into(), "FF".into(), "00".repeat(1281)] {
            assert!(Operation::Ingest { bytes }.bytes().is_err());
        }
        assert!(
            Operation::Answer {
                token: 1,
                bytes: "00".repeat(4096)
            }
            .bytes()
            .is_ok()
        );
        assert!(
            Operation::Answer {
                token: 1,
                bytes: "00".repeat(4097)
            }
            .bytes()
            .is_err()
        );
    }
}
