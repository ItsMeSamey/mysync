// SPDX-License-Identifier: GPL-3.0-only
//! One coherent own-account device roster, not folder availability, pairing or a grant.
//! This finite typed reader never registers an app, starts a Provider, or accesses files.
use centeral_sdk::{Client, protocol::DeviceRecord};
use serde::Serialize;
use std::{collections::BTreeSet, io::{self, Write}, time::Duration};
type R<T> = Result<T, &'static str>;
const HEADER_MAX: usize = 65536;
const MAX_DEVICES: usize = 2048;
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Peer { id: String, name: String }
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Roster {
    kind: &'static str,
    version: u16,
    account: String,
    local_device: String,
    devices: Vec<Peer>,
}
fn hex64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn project(account: String, rows: &[DeviceRecord]) -> R<Roster> {
    if !hex64(&account) || rows.len() > MAX_DEVICES {
        return Err("linked_devices_roster_invalid");
    }
    let mut seen = BTreeSet::new();
    let mut local_device = None;
    let mut devices = Vec::new();
    for row in rows {
        if !hex64(&row.id) || !seen.insert(row.id.as_str()) || (row.current && row.revoked) {
            return Err("linked_devices_roster_invalid");
        }
        if row.revoked { continue; }
        if row.current {
            if local_device.replace(row.id.clone()).is_some() { return Err("linked_devices_roster_invalid"); }
            continue;
        }
        if row.name.trim().is_empty() || row.name.len() > 512 || row.name.chars().any(char::is_control) {
            return Err("linked_devices_roster_invalid");
        }
        devices.push(Peer { id: row.id.clone(), name: row.name.clone() });
    }
    devices.sort_unstable_by(|a,b| a.id.cmp(&b.id));
    Ok(Roster { kind:"devices", version:1, account, local_device:local_device.ok_or("linked_devices_roster_invalid")?, devices })
}
async fn read_roster(client: &Client) -> R<Roster> {
    let (account, _) = client.identity().await.map_err(|_| "linked_devices_provider_unavailable")?;
    let rows = client.devices().await.map_err(|_| "linked_devices_provider_unavailable")?;
    project(account, &rows)
}
async fn coherent() -> R<Roster> {
    // Existing native read-only desktop observer is explicitly admitted only
    // for this app route; do not broaden the Provider authorization or register
    // the folder app. The selected transfer independently validates its own
    // exact application registration, reviewed export and original peer.
    let source = Client::connect("com.centeral.desktop.qt").await
        .map_err(|_| "linked_devices_provider_unavailable")?;
    let pinned = source.pin_provider_generation().await.map_err(|_| "linked_devices_provider_unavailable")?;
    let before = pinned.desktop_status_revision(None, Duration::ZERO).await
        .map_err(|_| "linked_devices_provider_unavailable")?;
    let first = read_roster(&pinned).await?;
    let current = read_roster(&pinned).await?;
    let after = pinned.desktop_status_revision(None, Duration::ZERO).await
        .map_err(|_| "linked_devices_provider_unavailable")?;
    let actual = source.pin_provider_generation().await.map_err(|_| "linked_devices_provider_changed")?;
    if before != after || after.0 == 0 || after.1 == 0 || after.0 == u64::MAX || after.1 > after.0
        || first != current || !pinned.shares_pinned_provider_generation(&actual) {
        return Err("linked_devices_provider_changed");
    }
    Ok(current)
}
fn write_roster(output: &mut impl Write, roster: &Roster) -> R<()> {
    let header = serde_json::to_vec(roster).map_err(|_| "linked_devices_output_invalid")?;
    if header.is_empty() || header.len() > HEADER_MAX {
        return Err("linked_devices_output_bound");
    }
    // Same bounded header/raw framing used by the retained transfer helper.
    // This one-shot read has no raw payload and no stdin command.
    output.write_all(&(header.len() as u32).to_be_bytes())
        .and_then(|_|output.write_all(&header))
        .and_then(|_|output.write_all(&0u32.to_be_bytes()))
        .and_then(|_|output.flush())
        .map_err(|_| "linked_devices_output_failed")
}
pub(super) async fn run() -> R<()> {
    let roster = tokio::time::timeout(Duration::from_secs(8), coherent()).await
        .map_err(|_| "linked_devices_timeout")??;
    write_roster(&mut io::stdout().lock(), &roster)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: char,name:&str,current:bool,revoked:bool)->DeviceRecord {
        DeviceRecord {id:id.to_string().repeat(64),name:name.into(),platform:"owned".into(),
            current,revoked,added_at:1,last_seen_at:1}
    }
    #[test]
    fn roster_excludes_local_and_revoked_sorts_by_exact_device_and_has_no_other_fields() {
        let rows=vec![row('c',"Same",false,false),row('a',"Local",true,false),
            row('d',"Revoked",false,true),row('b',"Same",false,false)];
        let roster=project("e".repeat(64),&rows).unwrap();
        assert_eq!(roster.local_device,"a".repeat(64));
        assert_eq!(roster.devices.iter().map(|d|d.id.clone()).collect::<Vec<_>>(),vec!["b".repeat(64),"c".repeat(64)]);
        let mut frame=Vec::new();write_roster(&mut frame,&roster).unwrap();
        let n=u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(frame.len(),n+8);assert_eq!(&frame[n+4..],&[0;4]);
        let value:serde_json::Value=serde_json::from_slice(&frame[4..n+4]).unwrap();
        assert_eq!(value.as_object().unwrap().len(),5);
        assert_eq!(value["kind"],"devices");assert_eq!(value["version"],1);
        assert_eq!(value["devices"][0].as_object().unwrap().len(),2);
        assert_eq!(value["devices"][0]["name"],"Same");
    }
    #[test]
    fn invalid_owner_duplicate_revoked_local_and_malformed_id_or_label_fail_closed() {
        let local=row('a',"Local",true,false);let peer=row('b',"Peer",false,false);
        let valid=vec![local.clone(),peer.clone()];assert!(project("e".repeat(64),&valid).is_ok());
        assert!(project("F".repeat(64),&valid).is_err());
        assert!(project("e".repeat(64),&[peer.clone()]).is_err());
        assert!(project("e".repeat(64),&[local.clone(),peer.clone(),peer.clone()]).is_err());
        let mut wrong=local.clone();wrong.revoked=true;assert!(project("e".repeat(64),&[wrong,peer.clone()]).is_err());
        let mut wrong=peer.clone();wrong.current=true;assert!(project("e".repeat(64),&[local.clone(),wrong]).is_err());
        let mut wrong=peer.clone();wrong.id="F".repeat(64);assert!(project("e".repeat(64),&[local.clone(),wrong]).is_err());
        let mut wrong=peer;wrong.name="x\n".into();assert!(project("e".repeat(64),&[local,wrong]).is_err());
    }
}
