//! Read-only checks for concrete offload paths that lack synchronous teardown proof.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Flowtable {
    family: String,
    table: String,
    name: String,
    handle: u64,
    devices: Vec<String>,
}
fn flowtables(value: &Value) -> Result<Vec<Flowtable>, String> {
    let mut result = Vec::new();
    for row in entries(value)? {
        if row.get("metainfo").is_some() {
            continue;
        }
        let Some(row) = row.get("flowtable") else {
            continue;
        };
        let family = row
            .get("family")
            .and_then(Value::as_str)
            .ok_or("Flowtable family absent")?;
        if family == "ip6" {
            continue;
        }
        if !matches!(family, "ip" | "inet") {
            return Err("Unsupported flowtable family observation".into());
        }
        let name = |key| {
            row.get(key)
                .and_then(Value::as_str)
                .filter(|v| {
                    !v.is_empty()
                        && v.len() <= 255
                        && v.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                })
                .map(str::to_owned)
                .ok_or_else(|| "Flowtable name cannot be inspected exactly".to_owned())
        };
        let devices = match row.get("dev") {
            Some(Value::String(v)) => vec![v.clone()],
            Some(Value::Array(values)) => values
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or("Invalid flowtable device")
                })
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err("Flowtable device inventory absent".into()),
        };
        if devices.is_empty()
            || devices.iter().any(|v| {
                v.is_empty()
                    || v.len() > 16
                    || !v
                        .trim_end_matches('*')
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                    || v.matches('*').count() > 1
            })
        {
            return Err("Unsupported flowtable device selector".into());
        }
        result.push(Flowtable {
            family: family.into(),
            table: name("table")?,
            name: name("name")?,
            handle: row
                .get("handle")
                .and_then(Value::as_u64)
                .filter(|v| *v != 0)
                .ok_or("Flowtable handle absent")?,
            devices,
        });
    }
    Ok(result)
}
fn device_matches(pattern: &str, name: &str) -> bool {
    pattern
        .strip_suffix('*')
        .map_or(pattern == name, |prefix| name.starts_with(prefix))
}
fn hardware_enabled(text: &str, table: &Flowtable) -> Result<bool, String> {
    // nft 1.1.1's JSON flowtable printer omits flags. Its normal printer emits
    // this standalone declaration; names were restricted above before inspection.
    if text
        .lines()
        .filter(|line| line.trim() == format!("flowtable {} {{", table.name))
        .count()
        != 1
        || !text
            .lines()
            .any(|line| line.trim() == format!("table {} {} {{", table.family, table.table))
    {
        return Err("Original flowtable text observation changed".into());
    }
    let mut offload = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("flags ") {
            if line.trim_end_matches(';') != "flags offload" || offload {
                return Err("Unrecognized flowtable offload flags".into());
            }
            offload = true;
        }
    }
    Ok(offload)
}
fn plain_egress(rows: &[Value], egress: &OwnedLinkName) -> bool {
    rows.len() == 1
        && integer(rows[0].get("ifindex")) == Some(egress.index)
        && rows[0].get("ifname").and_then(Value::as_str) == Some(egress.name.as_str())
        && rows[0].get("master").is_none()
        && rows[0].get("link_index").is_none()
        && rows[0].get("linkinfo").is_none()
}
pub(super) async fn verify(
    owner: &FirewallOwner,
    progress: &watch::Sender<String>,
) -> Result<(), String> {
    queue_check::require_inspectable_legacy_hooks()?;
    let ruleset = nft(
        &["-j".into(), "-n".into(), "list".into(), "ruleset".into()],
        progress,
    )
    .await?;
    queue_check::verify(&ruleset, owner)?;
    let argv = ["-j".into(), "list".into(), "flowtables".into()];
    let before = flowtables(&ruleset)?;
    let mut hardware = Vec::new();
    for table in &before {
        let argv = vec![
            "list".into(),
            "flowtable".into(),
            table.family.clone(),
            serde_json::to_string(&table.table).map_err(|e| e.to_string())?,
            serde_json::to_string(&table.name).map_err(|e| e.to_string())?,
        ];
        let receipt = run_fixed_program(NFT, &argv, progress).await;
        if !receipt.successful() {
            return Err("Flowtable capability inspection did not close successfully".into());
        }
        if hardware_enabled(&receipt.stdout, table)? {
            hardware.push(table);
        }
    }
    if before != flowtables(&nft(&argv, progress).await?)? {
        return Err("Flowtable configuration changed during inspection".into());
    }
    if hardware.is_empty() {
        return Ok(());
    }
    let scope = &owner.firewall.scope;
    let links = read_json(
        &[
            "-j".into(),
            "-d".into(),
            "link".into(),
            "show".into(),
            "dev".into(),
            scope.egress.link.name.clone(),
        ],
        progress,
    )
    .await?;
    for table in hardware {
        let directly_relevant = table.devices.iter().any(|pattern| {
            device_matches(pattern, &scope.tun.name)
                || device_matches(pattern, &scope.egress.link.name)
        });
        if directly_relevant || !plain_egress(&links, &scope.egress.link) {
            return Err(format!(
                "Subnet routing cannot safely retire hardware-offload flowtable {}/{}/{} on this egress topology; existing rules were not changed",
                table.family, table.table, table.name
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hardware_flags_are_read_from_the_actual_text_not_absent_json_fields() {
        let rows = json!({"nftables":[{"flowtable":{"family":"inet","table":"host","name":"fast","handle":5,"dev":["eth0","lan*"]}}]});
        let table = flowtables(&rows).unwrap().remove(0);
        assert!(!hardware_enabled("table inet host {\n flowtable fast {\n hook ingress priority 0\n devices = { eth0, lan* }\n }\n}", &table).unwrap());
        assert!(
            hardware_enabled(
                "table inet host {\n flowtable fast {\n flags offload\n }\n}",
                &table
            )
            .unwrap()
        );
        assert!(
            hardware_enabled(
                "table inet host {\n flowtable replaced {\n flags offload\n }\n}",
                &table
            )
            .is_err()
        );
        assert!(device_matches("lan*", "lan3"));
        assert!(!device_matches("eth0", "eth1"));
    }
    #[test]
    fn unrelated_hardware_needs_observed_plain_egress_and_selectors_fail_closed() {
        let egress = OwnedLinkName {
            index: 2,
            name: "eth0".into(),
        };
        let original = json!({"ifindex":2,"ifname":"eth0"});
        assert!(plain_egress(std::slice::from_ref(&original), &egress));
        for key in ["master", "link_index", "linkinfo"] {
            let mut row = original.clone();
            row[key] = json!(3);
            assert!(!plain_egress(&[row], &egress));
        }
        let invalid = json!({"nftables":[{"flowtable":{"family":"inet","table":"host","name":"fast","handle":5,"dev":"e*h0"}}]});
        assert!(flowtables(&invalid).is_err());
    }
}
