//! Original create-echo ownership, never adoption from a later table listing.
use super::*;
use std::collections::BTreeSet;

pub(super) fn retain(owner: &mut FirewallOwner, receipt: &ChildReceipt) -> Result<(), String> {
    if owner.ownership != Ownership::Unknown || owner.snapshot.is_some() {
        return Err("Original router creation receipt already resolved".into());
    }
    if !receipt.started {
        // The fixed runner sets started only after spawn returned the original child.
        // This terminal state permits cleanup, but cannot retry creation.
        owner.ownership = Ownership::NotCreated;
        return Err("Original router create command did not start".into());
    }
    if !receipt.successful() {
        return Err("Original router create reply incomplete; ownership remains unresolved".into());
    }
    let snapshot = decode(owner, &receipt.stdout)?;
    owner.snapshot = Some(snapshot);
    owner.ownership = Ownership::Owned;
    Ok(())
}

pub(super) fn rule_counts(owner: &FirewallOwner) -> BTreeMap<&'static str, usize> {
    BTreeMap::from([
        ("host", 2),
        ("local", 2),
        ("transit", denied_addresses(owner).len() * 2 + 6),
        ("translate", 1),
        ("learn", 3),
    ])
}

fn decode(owner: &FirewallOwner, output: &str) -> Result<Value, String> {
    let expected = rule_counts(owner);
    let total = 7 + expected.values().sum::<usize>();
    let value: Value =
        serde_json::from_str(output).map_err(|_| "Invalid original router create JSON")?;
    if value.as_object().map(|object| object.len()) != Some(1) {
        return Err("Unexpected original router create envelope".into());
    }
    let rows = entries(&value)?;
    if rows.len() != total {
        return Err("Incomplete or extra original router create inventory".into());
    }
    let mut unwrapped = Vec::with_capacity(total);
    let mut chains = BTreeSet::new();
    let mut handles = BTreeSet::new();
    let mut counts = BTreeMap::new();
    let mut tables = 0;
    let mut sets = 0;
    for row in rows {
        let wrapper = row
            .as_object()
            .ok_or("Invalid original create notification")?;
        if wrapper.len() != 1 {
            return Err("Ambiguous original create notification".into());
        }
        let (command, object) = wrapper
            .iter()
            .next()
            .ok_or("Empty original create notification")?;
        let object = object
            .as_object()
            .ok_or("Invalid original created object")?;
        if object.len() != 1 {
            return Err("Ambiguous original created object".into());
        }
        let (kind, body) = object
            .iter()
            .next()
            .ok_or("Missing original created object")?;
        if command != "add" && !(kind == "table" && command == "create") {
            return Err("Unexpected original create notification operation".into());
        }
        let body = body
            .as_object()
            .ok_or("Invalid original created object fields")?;
        let string = |key| body.get(key).and_then(Value::as_str);
        if string("family") != Some("inet") {
            return Err("Foreign original create family".into());
        }
        let handle = body
            .get("handle")
            .and_then(Value::as_u64)
            .filter(|value| *value != 0)
            .ok_or("Missing original created kernel handle")?;
        if !handles.insert((kind.clone(), handle)) {
            return Err("Repeated original created kernel handle".into());
        }
        if kind != "table" && string("table") != Some(owner.table.as_str()) {
            return Err("Foreign original created table".into());
        }
        match kind.as_str() {
            "table" => {
                tables += 1;
                if string("name") != Some(owner.table.as_str())
                    || string("comment") != Some(owner.generation.as_str())
                {
                    return Err("Original created table binding differs".into());
                }
            }
            "chain" => {
                let name = string("name").ok_or("Unnamed original created chain")?;
                if !expected.contains_key(name) || !chains.insert(name.to_owned()) {
                    return Err("Unexpected or repeated original created chain".into());
                }
            }
            "set" => {
                sets += 1;
                if string("name") != Some("flows")
                    || body.get("size").and_then(Value::as_u64) != Some(MAX_FLOWS as u64)
                    || body.get("flags") != Some(&json!(["dynamic"]))
                    || body.get("elem").is_some()
                    || body.get("count").is_some()
                {
                    return Err("Unexpected original created flow set".into());
                }
            }
            "rule" => {
                let chain = string("chain").ok_or("Unbound original created rule")?;
                if !expected.contains_key(chain)
                    || !body
                        .get("expr")
                        .and_then(Value::as_array)
                        .is_some_and(|expr| !expr.is_empty())
                {
                    return Err("Unexpected or incomplete original created rule".into());
                }
                *counts.entry(chain.to_owned()).or_insert(0usize) += 1;
            }
            _ => return Err("Unexpected original created object kind".into()),
        }
        unwrapped.push(Value::Object(object.clone()));
    }
    if tables != 1
        || sets != 1
        || chains.len() != expected.len()
        || expected
            .iter()
            .any(|(chain, count)| counts.get(*chain) != Some(count))
    {
        return Err("Incomplete original created object inventory".into());
    }
    // Keep every nonmutable field, kernel handle and per-chain rule ordering.
    // Upstream echo can omit an undelinearizable rule even with exit0, so output
    // completeness and the exact expected object counts are both necessary.
    configuration(&json!({"nftables": unwrapped}), &owner.table)
}
