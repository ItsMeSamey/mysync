//! Whole encrypted TCP stream goodput; software loopback, not physical LAN.
use super::*;
use centeral_sdk::protocol::{PersistentForwardOperationPhase, SessionOperationId};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const APP: &str = "owned.goodput.tcp";
const TUNNEL: &str = "owned-goodput-raw";
const CHUNK: usize = 64 * 1024;
const WARMUP: u64 = 1024 * 1024;
const PAYLOAD: u64 = 8 * 1024 * 1024;

#[derive(Serialize)]
struct Sample {
    payload_bytes: u64,
    elapsed_ns: u128,
    verified_digest: String,
    integrity_ok: bool,
    payload_mib_per_second: f64,
}

fn byte_at(offset: u64) -> u8 {
    ((offset.wrapping_mul(31).wrapping_add(17)) % 251) as u8
}

async fn destination(listener: &TcpListener, expected: u64) -> Result<(), String> {
    let (mut socket, address) = listener.accept().await.map_err(|e| e.to_string())?;
    if !address.ip().is_loopback() {
        return Err("destination accepted non-loopback source".into());
    }
    let mut buffer = vec![0u8; CHUNK];
    let mut count = 0u64;
    let mut hash = Sha256::new();
    loop {
        let read = socket.read(&mut buffer).await.map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        let end = count
            .checked_add(read as u64)
            .ok_or("payload count overflow")?;
        if end > expected {
            return Err("destination received excess payload".into());
        }
        if buffer[..read]
            .iter()
            .enumerate()
            .any(|(index, byte)| *byte != byte_at(count + index as u64))
        {
            return Err("destination payload integrity mismatch".into());
        }
        hash.update(&buffer[..read]);
        count = end;
    }
    if count != expected {
        return Err("destination payload ended early".into());
    }
    let digest: [u8; 32] = hash.finalize().into();
    // This acknowledgment cannot be generated until the real destination saw
    // EOF and independently checked every delivered byte.
    let mut acknowledgment = [0u8; 40];
    acknowledgment[..8].copy_from_slice(&count.to_be_bytes());
    acknowledgment[8..].copy_from_slice(&digest);
    socket
        .write_all(&acknowledgment)
        .await
        .map_err(|e| e.to_string())?;
    socket.shutdown().await.map_err(|e| e.to_string())
}

async fn source(port: u16, bytes: u64) -> Result<Sample, String> {
    let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|e| e.to_string())?;
    let mut buffer = vec![0u8; CHUNK];
    let mut count = 0u64;
    let mut hash = Sha256::new();
    // One monotonic clock. Includes generation/hash/write/ACK work, excludes
    // listener setup and source connect. This is useful delivered payload rate.
    let mut started = None;
    while count < bytes {
        let size = usize::try_from((bytes - count).min(CHUNK as u64)).map_err(|e| e.to_string())?;
        for (index, byte) in buffer[..size].iter_mut().enumerate() {
            *byte = byte_at(count + index as u64);
        }
        hash.update(&buffer[..size]);
        started.get_or_insert_with(Instant::now);
        socket
            .write_all(&buffer[..size])
            .await
            .map_err(|e| e.to_string())?;
        count += size as u64;
    }
    socket.shutdown().await.map_err(|e| e.to_string())?;
    let mut acknowledgment = [0u8; 40];
    socket
        .read_exact(&mut acknowledgment)
        .await
        .map_err(|e| e.to_string())?;
    let digest: [u8; 32] = hash.finalize().into();
    if acknowledgment[..8] != bytes.to_be_bytes() || acknowledgment[8..] != digest {
        return Err("count/digest acknowledgment mismatch".into());
    }
    let elapsed = started.ok_or("no payload write occurred")?.elapsed();
    if elapsed.is_zero() {
        return Err("zero measurement interval".into());
    }
    if socket
        .read(&mut [0u8; 1])
        .await
        .map_err(|e| e.to_string())?
        != 0
    {
        return Err("unexpected bytes after destination acknowledgment".into());
    }
    Ok(Sample {
        payload_bytes: bytes,
        elapsed_ns: elapsed.as_nanos(),
        verified_digest: hex::encode(digest),
        integrity_ok: true,
        payload_mib_per_second: bytes as f64 / 1_048_576.0 / elapsed.as_secs_f64(),
    })
}

async fn transfer(listener: &TcpListener, port: u16, bytes: u64) -> Result<Sample, String> {
    // No detached data task; both socket futures are owned by this bounded scope.
    let (sent, received) = tokio::join!(source(port, bytes), destination(listener, bytes));
    received?;
    sent
}

fn save_intent(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.write_all(&serde_json::to_vec(value).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    std::fs::File::open(path.parent().ok_or("intent parent absent")?)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| e.to_string())
}

async fn bounded_stage(
    duration: Duration,
    phase: &str,
    work: impl std::future::Future<Output = Result<(), String>>,
) -> Option<String> {
    // Catch a poll panic without a desktop-only dependency. The timed owner is
    // retained until the result is observed; fixture owners live in the caller.
    let mut timed = Box::pin(tokio::time::timeout(duration, work));
    let result = std::future::poll_fn(|context| {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            timed.as_mut().poll(context)
        })) {
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Ok(std::task::Poll::Ready(result)) => std::task::Poll::Ready(Ok(result)),
            Err(_) => std::task::Poll::Ready(Err(())),
        }
    })
    .await;
    match result {
        Ok(Ok(Ok(()))) => None,
        Ok(Ok(Err(error))) => Some(format!("{phase}: {error}")),
        Ok(Err(_)) => Some(format!("{phase}: timeout; no completion inferred")),
        Err(()) => Some(format!("{phase}: panic; no completion inferred")),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit owned encrypted-loopback SDK TCP goodput; root schedules resource admission"]
async fn sdk_persistent_tcp_software_loopback_goodput() {
    let mut fixture = OwnedGoodputPair::new().expect("create retained owned fixture");
    eprintln!(
        "owned TCP goodput retained fixture: {}",
        fixture.root().display()
    );
    let setup_started = Instant::now();
    let setup = bounded_stage(Duration::from_secs(90), "setup", fixture.setup()).await;
    let setup_elapsed_ns = setup_started.elapsed().as_nanos();
    let mut errors: Vec<String> = setup.into_iter().collect();
    let mut cleanup_errors = Vec::new();
    let mut sender = None;
    let mut operation = None;
    let mut sample = None;
    let mut warmup = None;
    let mut metrics_before = None;
    let mut metrics_after = None;
    let mut stage_timings_before = None;
    let mut stage_timings_after = None;
    let mut closed_receipt = None;
    if errors.is_empty() {
        // Only these newly owned fixture services opt into aggregate timing.
        for service in &fixture.services {
            service.tcp_v2.enable_timing_for_test();
        }
        let exercise = bounded_stage(Duration::from_secs(120), "measurement", async {
            let source_client = fixture.client(0, APP).await?;
            let destination_client = fixture.client(1, APP).await?;
            for client in [&source_client, &destination_client] {
                client.register_app("Owned TCP goodput", vec!["centeral.tunnel.tcp.v2".into()]).await.map_err(|e| e.to_string())?;
            }
            sender = Some(source_client);
            let source_client = sender.as_ref().ok_or("source client absent")?;
            let raw = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(|e| e.to_string())?;
            destination_client.register_tunnel(TUNNEL, "Owned goodput destination", TunnelTransport::Tcp,
                "127.0.0.1", raw.local_addr().map_err(|e| e.to_string())?.port()).await.map_err(|e| e.to_string())?;
            let source_side = fixture.side(0)?;
            let destination_side = fixture.side(1)?;
            destination_client.set_tunnel_access(TUNNEL, Target::Account { public_key: source_side.account_id.clone() }, true)
                .await.map_err(|e| e.to_string())?;
            let target = Target::account_device(destination_side.account_id, destination_side.device_id);
            let id = SessionOperationId { namespace: hex::encode(rand::random::<[u8; 16]>()), sequence: 1 };
            save_intent(&fixture.root().join("tcp-operation-intent.json"), &serde_json::json!({
                "operation_id":id,"expected_account":source_side.account_id,"target":target,"tunnel_id":TUNNEL,"local_port":0
            }))?;
            operation = Some(id.clone()); // Retain identity before uncertain dispatch.
            let opened = source_client.open_persistent_tcp_forward_operation(id.clone(), &source_side.account_id, target.clone(), TUNNEL, 0)
                .await.map_err(|e| e.to_string())?;
            if !opened.provider_current || opened.phase != PersistentForwardOperationPhase::Open { return Err("persistent operation not open in pinned Provider".into()); }
            let forward = opened.forward.ok_or("open receipt missing listener")?;
            if forward.target != target || forward.host != "127.0.0.1" { return Err("forward identity/bind mismatch".into()); }
            warmup = Some(transfer(&raw, forward.port, WARMUP).await?);
            loop {
                let status = source_client.get_persistent_tcp_forward_operation(id.clone(), &source_side.account_id).await.map_err(|e| e.to_string())?
                    .ok_or("warmup operation absent")?;
                let forward = status.forward.ok_or("warmup forward absent")?;
                if forward.active_connections == 0 && forward.pending_cleanup_connections == 0 && forward.untracked_cleanup_connections == 0 { break; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            metrics_before = Some(source_client.connection_metrics().await.map_err(|e| e.to_string())?);
            stage_timings_before = Some(timing_snapshot(&fixture));
            sample = Some(transfer(&raw, forward.port, PAYLOAD).await?);
            metrics_after = Some(source_client.connection_metrics().await.map_err(|e| e.to_string())?);
            stage_timings_after = Some(timing_snapshot(&fixture));
            Ok::<(), String>(())
        }).await;
        if let Some(error) = exercise {
            errors.push(error);
        }
    }
    // Preserve partial aggregate observations on failure before cleanup changes owners.
    let stage_timings_before_cleanup = timing_snapshot(&fixture);
    // Keep peer drivers and both SDK endpoints alive for real cleanup delivery.
    if let (Some(sender), Some(operation)) = (sender.as_ref(), operation.as_ref()) {
        let close = bounded_stage(Duration::from_secs(30), "operation_close", async {
            loop {
                let record = sender
                    .close_persistent_tcp_forward_operation(
                        operation.clone(),
                        &fixture.side(0)?.account_id,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                let complete = record.phase == PersistentForwardOperationPhase::Closed
                    && record.close.as_ref().is_some_and(|close| {
                        close.local_closed
                            && close.remote_confirmed
                            && close.pending_connections.is_empty()
                            && close.untracked_cleanup_connections == 0
                    });
                let never_admitted = matches!(
                    record.phase,
                    PersistentForwardOperationPhase::Cancelled
                        | PersistentForwardOperationPhase::Failed
                ) && record.forward.is_none()
                    && record.close.is_none();
                closed_receipt = Some(record);
                if complete || never_admitted {
                    return Ok::<(), String>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if let Some(error) = close {
            cleanup_errors.push(error);
        }
    }
    let cleanup = bounded_stage(
        Duration::from_secs(45),
        "fixture_cleanup",
        fixture.cleanup(),
    )
    .await;
    if let Some(error) = cleanup {
        cleanup_errors.push(error);
    }
    let remaining = fixture.owned_remaining();
    let result = serde_json::json!({
        "status":if !cleanup_errors.is_empty() || !remaining.is_empty() { "FAILED_UNJOINED" } else if errors.is_empty() { "MEASURED" } else { "FAILED_WITH_JOINED_FIXTURE" },
        "failure_containment":"Any subsequent test runtime/process teardown is separate containment, never normal join proof",
        "measurement_kind":"software-loopback encrypted persistent TCP SDK operation",
        "timing":"immediately before first payload write through validated count/SHA256 ACK after destination EOF; source monotonic clock",
        "compiler_optimization":"external artifact binding required; release directory is not optimization evidence",
        "cpu_rss_source_artifact":"external wrapper binding required",
        "payload_bytes":PAYLOAD,"warmup_bytes":WARMUP,"setup_elapsed_ns":setup_elapsed_ns,
        "measurement_complete":sample.is_some() && errors.is_empty() && cleanup_errors.is_empty() && remaining.is_empty(),
        "sample":sample,"warmup":warmup,"connection_metrics_before":metrics_before,"connection_metrics_after":metrics_after,
        "test_only_stage_timings": {
            "before_sample": stage_timings_before,
            "after_sample": stage_timings_after,
            "before_cleanup": stage_timings_before_cleanup,
            "units": "nanoseconds; sums overlap and must not be added",
            "scope": "Owned TCP Payload encoding (JSON or negotiated binary); network queue/admission plus encrypted write completion; matching remote Consumed accepted by coordinator queue. Includes observer overhead, excludes OS packet timestamps and CPU attribution."
        },
        "closed_receipt":closed_receipt,"errors":errors,"cleanup_errors":cleanup_errors,
        "owned_remaining":remaining,"retained_fixture_path":fixture.root(),
        "physical_lan_test":false,"maximum_throughput_claim":false
    });
    let output = fixture.root().join("tcp-goodput-result.json");
    save_intent(&output, &result).expect("durably retain measurement result");
    eprintln!("owned TCP goodput receipt: {}", output.display());
    assert!(
        errors.is_empty() && cleanup_errors.is_empty() && remaining.is_empty(),
        "owned TCP measurement incomplete; see {}",
        output.display()
    );
}

fn timing_snapshot(fixture: &OwnedGoodputPair) -> Vec<serde_json::Value> {
    fixture
        .services
        .iter()
        .enumerate()
        .map(|(side, service)| {
            serde_json::json!({
                "fixture_side": side,
                "sessions": service.tcp_v2.timing_snapshot_for_test(APP),
            })
        })
        .collect()
}

#[path = "persistent_udp_paired_tests.rs"]
mod udp;
