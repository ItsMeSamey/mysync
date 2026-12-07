//! Conservative reachability for foreign asynchronous verdicts on retained replies.
//! This reads rules; it never changes foreign queues, tables or hook ordering.
use super::*;
use std::collections::{BTreeSet, VecDeque};

type Chain = (String, String, String);
fn identity(row: &Value, key: &str) -> Result<Chain, String> {
    let text = |name| {
        row.get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or("Incomplete foreign nft identity")
    };
    Ok((text("family")?, text("table")?, text(key)?))
}
fn address_range(value: &Value) -> Option<(u32, u32)> {
    if let Some(text) = value.as_str() {
        let address = text.parse::<Ipv4Addr>().ok()?;
        return Some((u32::from(address), u32::from(address)));
    }
    let prefix = value.get("prefix")?;
    let address = prefix.get("addr")?.as_str()?.parse::<Ipv4Addr>().ok()?;
    let length = u32::try_from(prefix.get("len")?.as_u64()?).ok()?;
    if length > 32 {
        return None;
    }
    let mask = if length == 0 {
        0
    } else {
        u32::MAX << (32 - length)
    };
    let first = u32::from(address) & mask;
    Some((first, first | !mask))
}
fn disjoint_match(value: &Value, scope: &crate::subnet_helper::route_plan::FlowScope) -> bool {
    if value.get("op").and_then(Value::as_str) != Some("==") {
        return false;
    }
    let Some(left) = value.get("left") else {
        return false;
    };
    let Some(right) = value.get("right") else {
        return false;
    };
    if left.pointer("/ct/key").and_then(Value::as_str) == Some("direction") {
        return right.as_str() == Some("original") || right.as_u64() == Some(0);
    }
    if left.pointer("/meta/key").and_then(Value::as_str) == Some("nfproto") {
        return right.as_str() == Some("ipv6") || right.as_u64() == Some(10);
    }
    let Some(payload) = left.get("payload") else {
        return false;
    };
    if payload.get("protocol").and_then(Value::as_str) != Some("ip") {
        return false;
    }
    let Some((first, last)) = address_range(right) else {
        return false;
    };
    match payload.get("field").and_then(Value::as_str) {
        Some("saddr") => {
            let base = u32::from(scope.prefix.network());
            let end = base
                | u32::MAX
                    .checked_shr(u32::from(scope.prefix.length()))
                    .unwrap_or(0);
            last < base || first > end
        }
        Some("daddr") => [scope.consumer, scope.egress.source].iter().all(|ip| {
            let address = u32::from(*ip);
            address < first || address > last
        }),
        _ => false,
    }
}
fn transitions(
    value: &Value,
    current: &Chain,
    pending: &mut VecDeque<Chain>,
    maps: &BTreeMap<Chain, &Value>,
    depth: usize,
) -> Result<(), String> {
    if depth > 64 {
        return Err("Foreign verdict expression exceeds inspection depth".into());
    }
    match value {
        Value::Object(object) => {
            if object.contains_key("queue") {
                return Err(format!(
                    "Subnet routing cannot safely retire replies queued by {}/{}/{} before its return deny; existing rules were not changed",
                    current.0, current.1, current.2
                ));
            }
            if let Some(xt) = object.get("xt")
                && xt.get("type").and_then(Value::as_str) == Some("target")
            {
                return Err(format!(
                    "Subnet routing cannot inspect legacy target {} on its reply path; existing rules were not changed",
                    xt.get("name").and_then(Value::as_str).unwrap_or("unknown")
                ));
            }
            for key in ["jump", "goto"] {
                if let Some(target) = object.get(key) {
                    let target = target
                        .get("target")
                        .and_then(Value::as_str)
                        .ok_or("Unresolved foreign nft verdict target")?;
                    pending.push_back((current.0.clone(), current.1.clone(), target.into()));
                }
            }
            if let Some(map) = object.get("vmap") {
                let data = map.get("data").ok_or("Foreign verdict map data absent")?;
                if let Some(reference) = data.as_str() {
                    let name = reference
                        .strip_prefix('@')
                        .ok_or("Unresolved foreign verdict map reference")?;
                    let definition = maps
                        .get(&(current.0.clone(), current.1.clone(), name.into()))
                        .ok_or("Foreign verdict map is not in the observed ruleset")?;
                    if definition.get("map").and_then(Value::as_str) != Some("verdict") {
                        return Err("Foreign map does not expose typed verdicts".into());
                    }
                    if let Some(elements) = definition.get("elem") {
                        transitions(elements, current, pending, maps, depth + 1)?;
                    }
                }
            }
            for child in object.values() {
                transitions(child, current, pending, maps, depth + 1)?;
            }
        }
        Value::Array(values) => {
            for child in values {
                transitions(child, current, pending, maps, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}
pub(super) fn verify(ruleset: &Value, owner: &FirewallOwner) -> Result<(), String> {
    let rows = entries(ruleset)?;
    if rows.len() > 4096 {
        return Err("Router hook inventory exceeds inspection bound".into());
    }
    let mut chains = BTreeMap::new();
    let mut rules: BTreeMap<Chain, Vec<&Value>> = BTreeMap::new();
    let mut maps = BTreeMap::new();
    let mut pending = VecDeque::new();
    for row in rows {
        if let Some(map) = row.get("map")
            && maps.insert(identity(map, "name")?, map).is_some()
        {
            return Err("Repeated foreign map identity".into());
        }
        if let Some(chain) = row.get("chain") {
            let id = identity(chain, "name")?;
            if !matches!(id.0.as_str(), "ip" | "inet") || (id.0 == "inet" && id.1 == owner.table) {
                continue;
            }
            if chains.insert(id.clone(), chain).is_some() {
                return Err("Repeated foreign chain identity".into());
            }
            if let Some(hook) = chain.get("hook").and_then(Value::as_str) {
                let priority = chain
                    .get("prio")
                    .and_then(Value::as_i64)
                    .ok_or("Foreign hook priority absent")?;
                if (hook == "prerouting" && priority >= -200)
                    || (hook == "forward" && priority <= 0)
                {
                    pending.push_back(id);
                }
            }
        }
        if let Some(rule) = row.get("rule") {
            let id = identity(rule, "chain")?;
            if matches!(id.0.as_str(), "ip" | "inet") && !(id.0 == "inet" && id.1 == owner.table) {
                rules.entry(id).or_default().push(rule);
            }
        }
    }
    let mut visited = BTreeSet::new();
    while let Some(chain) = pending.pop_front() {
        if !visited.insert(chain.clone()) {
            continue;
        }
        if visited.len() > 512 || !chains.contains_key(&chain) {
            return Err("Unresolved or excessive foreign chain traversal".into());
        }
        for rule in rules.get(&chain).into_iter().flatten() {
            let expressions = rule
                .get("expr")
                .and_then(Value::as_array)
                .ok_or("Foreign rule expressions absent")?;
            for expression in expressions {
                if expression
                    .get("match")
                    .is_some_and(|value| disjoint_match(value, &owner.firewall.scope))
                {
                    break;
                }
                transitions(expression, &chain, &mut pending, &maps, 0)?;
            }
        }
    }
    Ok(())
}

pub(super) fn require_inspectable_legacy_hooks() -> Result<(), String> {
    use std::io::Read;
    let file = match std::fs::File::open("/proc/net/ip_tables_names") {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "Cannot inspect legacy IPv4 hook availability: {error}"
            ));
        }
    };
    let mut names = String::new();
    file.take(4097)
        .read_to_string(&mut names)
        .map_err(|e| e.to_string())?;
    if names.len() > 4096 || !names.trim().is_empty() {
        return Err("Subnet routing currently requires inspectable nftables IPv4 hooks; legacy iptables hooks are present and were not changed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rules(priority: i64, hook: &str, expressions: Value) -> Value {
        json!({"nftables":[{"chain":{"family":"inet","table":"host","name":"entry","hook":hook,"prio":priority}},
            {"rule":{"family":"inet","table":"host","chain":"entry","expr":expressions}}]})
    }
    #[test]
    fn relevant_queued_reply_is_rejected_but_pre_ct_and_disjoint_rules_are_not() {
        let owner = super::super::tests::owner();
        for (hook, priority) in [
            ("prerouting", -200),
            ("prerouting", -150),
            ("prerouting", -100),
            ("forward", -10),
            ("forward", 0),
        ] {
            assert!(verify(&rules(priority, hook, json!([{"queue":{"num":1}}])), &owner).is_err());
        }
        for (hook, priority) in [
            ("prerouting", -201),
            ("forward", 1),
            ("postrouting", 100),
            ("output", 0),
        ] {
            assert!(verify(&rules(priority, hook, json!([{"queue":{"num":1}}])), &owner).is_ok());
        }
        let disjoint = json!([{"match":{"op":"==","left":{"payload":{"protocol":"ip","field":"saddr"}},"right":{"prefix":{"addr":"203.0.113.0","len":24}}}},{"queue":{"num":1}}]);
        assert!(verify(&rules(0, "forward", disjoint), &owner).is_ok());
        // Merely arriving on another interface does not prove disjointness under Linux's weak host model.
        let interface_only = json!([{"match":{"op":"==","left":{"meta":{"key":"iifname"}},"right":"eth9"}},{"queue":{"num":1}}]);
        assert!(verify(&rules(0, "forward", interface_only), &owner).is_err());
    }
    #[test]
    fn reachable_jump_and_goto_cannot_hide_a_queue_and_old_maps_fail_explicitly() {
        let owner = super::super::tests::owner();
        for verdict in ["jump", "goto"] {
            let mut value = rules(0, "forward", json!([{(verdict):{"target":"queue-chain"}}]));
            value["nftables"].as_array_mut().unwrap().extend([
                json!({"chain":{"family":"inet","table":"host","name":"queue-chain"}}),
                json!({"rule":{"family":"inet","table":"host","chain":"queue-chain","expr":[{"queue":{"num":2}}]}})]);
            assert!(verify(&value, &owner).is_err());
        }
        let mut unrelated = rules(0, "forward", json!([{"accept":null}]));
        unrelated["nftables"].as_array_mut().unwrap().extend([
            json!({"chain":{"family":"inet","table":"host","name":"unused"}}),
            json!({"rule":{"family":"inet","table":"host","chain":"unused","expr":[{"queue":{"num":2}}]}})]);
        assert!(verify(&unrelated, &owner).is_ok());
        assert!(
            verify(
                &rules(
                    0,
                    "forward",
                    json!([{"vmap":{"key":{"meta":{"key":"l4proto"}},"data":"@verdicts"}}])
                ),
                &owner
            )
            .is_err()
        );
        let mut mapped = rules(
            0,
            "forward",
            json!([{"vmap":{"key":{"meta":{"key":"l4proto"}},"data":"@verdicts"}}]),
        );
        mapped["nftables"].as_array_mut().unwrap().push(json!({"map":{"family":"inet","table":"host","name":"verdicts","map":"verdict","elem":[[6,{"accept":null}],[17,{"drop":null}]]}}));
        assert!(verify(&mapped, &owner).is_ok());
        mapped["nftables"][2]["map"]["elem"][0][1] = json!({"queue":null});
        assert!(verify(&mapped, &owner).is_err());
    }
}
