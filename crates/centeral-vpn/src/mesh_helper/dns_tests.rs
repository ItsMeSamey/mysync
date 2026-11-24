//! Owned loopback DNS only; no TUN, helper privilege, resolver configuration or public network.
use super::{
    dns_codec::{NameAnswer, NameTarget, identity_label, zone},
    dns_server::{Reply, Server},
};
use std::{
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
    time::timeout,
};
fn query() -> Vec<u8> {
    let name = format!("{}.{}", identity_label("d-", &[2; 32]), zone(&[1; 32]));
    named_query(&name)
}
fn named_query(name: &str) -> Vec<u8> {
    let mut bytes = vec![0, 7, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        bytes.push(label.len() as u8);
        bytes.extend_from_slice(label.as_bytes());
    }
    bytes.extend_from_slice(&[0, 0, 1, 0, 1]);
    bytes
}
fn require(ok: bool, reason: &str) -> Result<(), String> {
    if ok { Ok(()) } else { Err(reason.into()) }
}
fn io(error: std::io::Error) -> String {
    error.to_string()
}
#[tokio::test]
async fn udp_and_tcp_use_original_loopback_port_and_exact_live_answer() {
    let mut server = Server::bind([1; 32]).expect("bind original owned DNS server");
    let endpoint = server.endpoint();
    let exercise = timeout(Duration::from_secs(5), async {
        let bytes = query();
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(io)?;
        udp.send_to(&bytes, endpoint).await.map_err(io)?;
        let q = server.next().await.ok_or("UDP provider query missing")?;
        require(
            q.target == NameTarget::Device([2; 32]),
            "wrong UDP identity",
        )?;
        let live = Arc::new(AtomicBool::new(true));
        q.answer
            .send(Reply::new(
                NameAnswer::Address(Ipv4Addr::new(100, 64, 1, 2)),
                Some(live.clone()),
            ))
            .map_err(|_| "UDP reply owner closed")?;
        let mut received = [0; 512];
        let (count, source) = udp.recv_from(&mut received).await.map_err(io)?;
        require(
            source == endpoint.into(),
            "UDP response used a different endpoint",
        )?;
        require(
            count >= 16 && received[count - 4..count] == [100, 64, 1, 2],
            "wrong exact UDP address answer",
        )?;
        let mut tcp = TcpStream::connect(endpoint).await.map_err(io)?;
        tcp.write_u16(bytes.len() as u16).await.map_err(io)?;
        tcp.write_all(&bytes).await.map_err(io)?;
        let q = server.next().await.ok_or("TCP provider query missing")?;
        require(
            q.target == NameTarget::Device([2; 32]),
            "wrong TCP identity",
        )?;
        // Revoke after admission but before the actual response is written.
        live.store(false, Ordering::Release);
        q.answer
            .send(Reply::new(
                NameAnswer::Address(Ipv4Addr::new(100, 64, 1, 2)),
                Some(live),
            ))
            .map_err(|_| "TCP reply owner closed")?;
        let length = usize::from(tcp.read_u16().await.map_err(io)?);
        require((12..=512).contains(&length), "TCP response bound")?;
        let mut response = vec![0; length];
        tcp.read_exact(&mut response).await.map_err(io)?;
        require(
            response[3] == 2 && response[6..8] == [0, 0],
            "revoked TCP reply was not SERVFAIL",
        )?;
        let mut tail = [0];
        require(
            tcp.read(&mut tail).await.map_err(io)? == 0,
            "original TCP response did not close",
        )?;
        let alias = named_query(&format!("LaPtop.{}", zone(&[1; 32])));
        udp.send_to(&alias, endpoint).await.map_err(io)?;
        let q = server.next().await.ok_or("alias UDP query missing")?;
        require(
            q.target == NameTarget::Alias("laptop".into()),
            "alias not normalized",
        )?;
        let alias_live = Arc::new(AtomicBool::new(true));
        q.answer
            .send(Reply::new(
                NameAnswer::Address(Ipv4Addr::new(100, 64, 1, 2)),
                Some(alias_live.clone()),
            ))
            .map_err(|_| "alias UDP owner closed")?;
        let (count, source) = udp.recv_from(&mut received).await.map_err(io)?;
        require(
            source == endpoint.into()
                && count > alias.len()
                && received[count - 4..count] == [100, 64, 1, 2],
            "alias UDP address missing",
        )?;
        require(
            received[12..alias.len()] == alias[12..],
            "alias question case not preserved",
        )?;
        let mut tcp = TcpStream::connect(endpoint).await.map_err(io)?;
        tcp.write_u16(alias.len() as u16).await.map_err(io)?;
        tcp.write_all(&alias).await.map_err(io)?;
        let q = server.next().await.ok_or("alias TCP query missing")?;
        require(
            q.target == NameTarget::Alias("laptop".into()),
            "wrong TCP alias",
        )?;
        alias_live.store(false, Ordering::Release);
        q.answer
            .send(Reply::new(
                NameAnswer::Address(Ipv4Addr::new(100, 64, 1, 2)),
                Some(alias_live),
            ))
            .map_err(|_| "alias TCP owner closed")?;
        let length = usize::from(tcp.read_u16().await.map_err(io)?);
        require((12..=512).contains(&length), "alias TCP response bound")?;
        let mut response = vec![0; length];
        tcp.read_exact(&mut response).await.map_err(io)?;
        require(
            response[3] == 2 && response[6..8] == [0, 0],
            "retired alias answer was not SERVFAIL",
        )?;
        require(
            tcp.read(&mut tail).await.map_err(io)? == 0,
            "alias TCP response did not close",
        )?;
        Ok::<(), String>(())
    })
    .await;
    // A failed exercise or timeout drops its clients and still joins the original worker.
    let closed = timeout(Duration::from_secs(5), server.join()).await;
    if !matches!(closed, Ok(Ok(()))) {
        // Preserve the exact unresolved task and sockets; timeout is not a close receipt.
        std::mem::forget(server);
        panic!("original DNS owner unresolved: {closed:?}; exercise: {exercise:?}");
    }
    let tcp_reserved = std::net::TcpListener::bind(endpoint).is_err();
    let udp_reserved = std::net::UdpSocket::bind(endpoint).is_err();
    drop(server);
    assert!(
        tcp_reserved && udp_reserved,
        "joined workers released a still-owned advertised endpoint"
    );
    assert!(
        matches!(exercise, Ok(Ok(()))),
        "owned DNS exchange failed: {exercise:?}"
    );
}
#[tokio::test]
async fn refusal_answers_pending_and_new_queries_without_actor_then_joins_original_owner() {
    let mut server = Server::bind([1; 32]).expect("bind original owned DNS server");
    let endpoint = server.endpoint();
    let exercise = timeout(Duration::from_secs(5), async {
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(io)?;
        udp.send_to(&query(), endpoint).await.map_err(io)?;
        let pending = server
            .next()
            .await
            .ok_or("original provider query absent")?;
        require(
            !pending.answer.is_closed(),
            "original query closed before refusal",
        )?;
        // Resolver restore may now wait or fail. No actor query polling is needed for refusal.
        server.refuse();
        let mut response = [0; 512];
        let (size, from) = udp.recv_from(&mut response).await.map_err(io)?;
        require(
            from == endpoint.into() && size >= 12 && response[3] == 2 && response[6..8] == [0, 0],
            "pending query did not receive SERVFAIL",
        )?;
        require(
            pending.answer.is_closed(),
            "refusal retained the old reply waiter",
        )?;
        let bytes = query();
        let mut tcp = TcpStream::connect(endpoint).await.map_err(io)?;
        tcp.write_u16(bytes.len() as u16).await.map_err(io)?;
        tcp.write_all(&bytes).await.map_err(io)?;
        let length = usize::from(tcp.read_u16().await.map_err(io)?);
        require((12..=512).contains(&length), "refusal response bound")?;
        let mut reply = vec![0; length];
        tcp.read_exact(&mut reply).await.map_err(io)?;
        require(
            reply[3] == 2 && reply[6..8] == [0, 0],
            "new query required actor polling or was not refused",
        )?;
        let mut tail = [0];
        require(
            tcp.read(&mut tail).await.map_err(io)? == 0,
            "refused TCP response did not close",
        )?;
        Ok::<(), String>(())
    })
    .await;
    let closed = timeout(Duration::from_secs(5), server.join()).await;
    if !matches!(closed, Ok(Ok(()))) {
        // Preserve the exact unresolved task and sockets; timeout is not a close receipt.
        std::mem::forget(server);
        panic!("original DNS owner unresolved: {closed:?}; exercise: {exercise:?}");
    }
    let tcp_reserved = std::net::TcpListener::bind(endpoint).is_err();
    let udp_reserved = std::net::UdpSocket::bind(endpoint).is_err();
    drop(server);
    assert!(
        tcp_reserved && udp_reserved,
        "refusal or join released the original endpoint early"
    );
    assert!(
        matches!(exercise, Ok(Ok(()))),
        "retained refusal exchange failed: {exercise:?}"
    );
}
