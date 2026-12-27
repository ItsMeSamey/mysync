// SPDX-License-Identifier: GPL-3.0-only
#![forbid(unsafe_code)]
use centeral_sdk::{Client, protocol::*};
use serde_json::{Value as V, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    time::Duration as D,
};
type R<T> = Result<T, Box<dyn std::error::Error>>;
const APP: &str = "dev.itsmesamey.mysync";
const PROTO: &str = "mysync.read.v1";
const MAX: usize = 600_000;
const DIR: &str = "vnd.android.document/directory";
fn line() -> R<V> {
    let mut data = vec![];
    io::stdin()
        .lock()
        .take(MAX as u64 + 1)
        .read_until(b'\n', &mut data)?;
    if data.len() > MAX {
        return Err("too large".into());
    }
    Ok(serde_json::from_slice(&data)?)
}
fn valid(q: &V) -> bool {
    let id = q["id"].as_str().unwrap_or("");
    match q["op"].as_str() {
        Some("roots") => q.as_object().is_some_and(|o| o.len() == 1),
        Some(op @ ("list" | "stat" | "read")) => {
            centeral_sdk::live_folder::valid_id(id)
                && (op != "read"
                    || (q["offset"].as_u64().is_some_and(|n| n <= i64::MAX as u64)
                        && q["length"]
                            .as_u64()
                            .is_some_and(|n| (1..=262144).contains(&n))))
        }
        _ => false,
    }
}
async fn check(c: &Client, id: &str, account: &str, out: bool) -> R<SessionPeerRecord> {
    let peer = c.session_peer(id).await?;
    if peer.account_public_key != account
        || peer.initiated_by_local != out
        || !c
            .devices()
            .await?
            .iter()
            .any(|d| !d.revoked && !d.current && d.id == peer.device_id)
    {
        return Err("peer".into());
    }
    Ok(peer)
}
async fn send(c: &Client, id: &str, v: &V, account: &str, out: bool) -> R<()> {
    let mut bytes = serde_json::to_vec(v)?;
    if bytes.len() > MAX {
        return Err("too big".into());
    }
    bytes.push(b'\n');
    let ctx = c.session_write_context(id).await?;
    if ctx.expected_account != account
        || ctx.expected_protocol != PROTO
        || ctx.expected_initiated_by_local != out
    {
        return Err("route".into());
    }
    for chunk in bytes.chunks(16384) {
        c.session_write_if_current(ctx.clone(), chunk.to_vec())
            .await?;
    }
    Ok(())
}
async fn serve(c: &Client, account: &str) -> R<()> {
    let mut cursor = 0;
    let mut pending = HashMap::new();
    loop {
        for e in c.wait_events_compact(cursor, 64, D::from_secs(8)).await? {
            cursor = e.sequence;
            pending.retain(|_, (time, _): &mut (std::time::Instant, Vec<u8>)| {
                time.elapsed() < D::from_secs(15)
            });
            match e.event {
                Event::SessionRequested(s)
                    if s.protocol == PROTO
                        && s.owner_app == APP
                        && s.transport == SessionTransport::ReliableStream =>
                {
                    if pending.len() < 16
                        && check(c, &s.id, account, false).await.is_ok()
                        && c.accept_session(&s.id).await.is_ok()
                    {
                        pending.insert(s.id, (std::time::Instant::now(), vec![]));
                    } else {
                        let _ = c.reject_session(&s.id).await;
                    }
                }
                Event::SessionData {
                    session_id: id,
                    payload,
                } if pending.contains_key(&id) => {
                    let buf = &mut pending.get_mut(&id).unwrap().1;
                    buf.extend(payload);
                    if buf.len() > 2048 {
                        pending.remove(&id);
                        let _ = c.close_session(&id).await;
                        continue;
                    }
                    if !buf.ends_with(b"\n") {
                        continue;
                    }
                    let (_, bytes) = pending.remove(&id).unwrap();
                    let Ok(q) = serde_json::from_slice::<V>(&bytes) else {
                        continue;
                    };
                    if !valid(&q) || check(c, &id, account, false).await.is_err() {
                        continue;
                    }
                    println!("{}", q);
                    io::stdout().flush()?;
                    let result = line()?;
                    if check(c, &id, account, false).await.is_ok() {
                        let _ = send(c, &id, &result, account, false).await;
                    }
                }
                _ => {}
            }
        }
    }
}
async fn request(c: &Client, account: &str, device: &str, q: &V) -> R<V> {
    let s = c
        .open_session(
            Target::Device {
                device_id: device.into(),
            },
            PROTO,
            SessionTransport::ReliableStream,
            Default::default(),
        )
        .await?;
    let r = tokio::time::timeout(D::from_secs(12), async {
        let mut buf = vec![];
        let mut cursor = 0;
        loop {
            let state = c.current_session(&s.id).await?.ok_or("gone")?;
            match state.status {
                SessionStatus::Requested => tokio::time::sleep(D::from_millis(40)).await,
                SessionStatus::Open => break,
                _ => return Err("closed".into()),
            }
        }
        if check(c, &s.id, account, true).await?.device_id != device {
            return Err("wrong peer".into());
        }
        send(c, &s.id, q, account, true).await?;
        loop {
            for e in c.wait_events_compact(cursor, 64, D::from_secs(3)).await? {
                cursor = e.sequence;
                if let Event::SessionData {
                    session_id,
                    payload,
                } = e.event
                {
                    if session_id != s.id {
                        continue;
                    }
                    buf.extend(payload);
                    if buf.len() > MAX + 1 {
                        return Err("limit".into());
                    }
                    if buf.ends_with(b"\n") {
                        check(c, &s.id, account, true).await?;
                        return Ok(serde_json::from_slice(&buf)?);
                    }
                }
            }
        }
    })
    .await;
    let _ = c.close_session(&s.id).await;
    r?
}
async fn run() -> R<()> {
    let c = Client::connect(APP)
        .await?
        .pin_provider_generation()
        .await?;
    let (account, _) = c.identity().await?;
    if c.app_registration_binding().await?.is_none() {
        c.register_app("MySync", vec![PROTO.into()]).await?;
    }
    if std::env::args().nth(1).as_deref() == Some("--serve") {
        if std::env::args().nth(2).as_ref() != Some(&account) {
            return Err("account".into());
        }
        return serve(&c, &account).await;
    }
    let mut q = line()?;
    let devices = c
        .devices()
        .await?
        .into_iter()
        .filter(|d| !d.current && !d.revoked)
        .map(|d| json!({"name":d.name,"id":format!("{}_{}",account,d.id),"mime":DIR,"size":0}))
        .collect::<Vec<_>>();
    if q["op"] == "roots" {
        println!("{}", json!(devices));
        return Ok(());
    }
    let id = q["id"].as_str().ok_or("id")?.to_owned();
    let (prefix, handle) = id.split_once('.').unwrap_or((&id, ""));
    let device = devices.iter().find(|d| d["id"] == prefix).ok_or("peer")?;
    let op = q["op"].as_str().ok_or("op")?.to_owned();
    if handle.is_empty() && op == "stat" {
        println!("{}", device);
        return Ok(());
    }
    if handle.is_empty() && op == "list" {
        q = json!({"op":"roots"})
    } else {
        q["id"] = json!(handle);
    }
    if !valid(&q) {
        return Err("request".into());
    }
    let mut result = request(&c, &account, prefix.split_once('_').ok_or("prefix")?.1, &q).await?;
    if op == "read" {
        let bytes = hex::decode(result["hex"].as_str().ok_or("data")?)?;
        if bytes.len() as u64 > q["length"].as_u64().unwrap() {
            return Err("length".into());
        }
        io::stdout().write_all(&bytes)?;
    } else {
        let fix = |v: &mut V| -> R<()> {
            let item = v["id"].as_str().ok_or("handle")?;
            if !centeral_sdk::live_folder::valid_id(item) {
                return Err("bad handle".into());
            }
            v["id"] = json!(format!("{prefix}.{item}"));
            Ok(())
        };
        if op == "list" {
            for item in result.as_array_mut().ok_or("list")? {
                fix(item)?
            }
        } else {
            fix(&mut result)?
        }
        println!("{}", result);
    }
    Ok(())
}
#[tokio::main(flavor = "current_thread")]
async fn main() {
    if run().await.is_err() {
        std::process::exit(1)
    }
}
