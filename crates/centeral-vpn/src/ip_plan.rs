//! Exact argv/readback helpers for the private Linux client route executor.
//! No command is executed here. Live link, lease journal and table-allocation guards remain required.
#![forbid(unsafe_code)]

use crate::route_plan::{Family, RouteOperation};
use serde_json::Value;

const OWN_PROTOCOL: &str = "192";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IpArguments(pub Vec<String>);

/// The helper must freshly match this pair against its still-owned TUN before dispatching an
/// interface operation. A reused name is not an identity match; never resolve a name as proof alone.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnedLinkName {
    pub index: u32,
    pub name: String,
}
impl OwnedLinkName {
    pub fn valid(&self) -> bool {
        self.index != 0
            && !self.name.is_empty()
            && self.name.len() <= 15
            && self
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    }
}

pub fn arguments(operation: &RouteOperation, link: &OwnedLinkName) -> Result<IpArguments, String> {
    if !link.valid() {
        return Err("Invalid owned interface identity".into());
    }
    let family_flag = |family: Family| match family {
        Family::Ipv4 => "-4",
        Family::Ipv6 => "-6",
    };
    let argv: Vec<String> = match operation {
        RouteOperation::AddUnreachableDefault {
            family,
            table,
            metric,
        }
        | RouteOperation::RemoveExactUnreachableDefault {
            family,
            table,
            metric,
        } => {
            let verb = if matches!(operation, RouteOperation::AddUnreachableDefault { .. }) {
                "add"
            } else {
                "del"
            };
            vec![
                family_flag(*family).into(),
                "route".into(),
                verb.into(),
                "unreachable".into(),
                "default".into(),
                "table".into(),
                table.to_string(),
                "metric".into(),
                metric.to_string(),
                "protocol".into(),
                OWN_PROTOCOL.into(),
            ]
        }
        RouteOperation::AddInterfaceDefault {
            family,
            table,
            interface_index,
            metric,
        }
        | RouteOperation::RemoveExactInterfaceDefault {
            family,
            table,
            interface_index,
            metric,
        } => {
            if *interface_index != link.index {
                return Err("Interface generation mismatch".into());
            }
            let verb = if matches!(operation, RouteOperation::AddInterfaceDefault { .. }) {
                "add"
            } else {
                "del"
            };
            vec![
                family_flag(*family).into(),
                "route".into(),
                verb.into(),
                "default".into(),
                "table".into(),
                table.to_string(),
                "dev".into(),
                link.name.clone(),
                "metric".into(),
                metric.to_string(),
                "protocol".into(),
                OWN_PROTOCOL.into(),
            ]
        }
        RouteOperation::AddUnmarkedRule {
            family,
            table,
            priority,
            except_mark,
        }
        | RouteOperation::RemoveExactUnmarkedRule {
            family,
            table,
            priority,
            except_mark,
        } => {
            let verb = if matches!(operation, RouteOperation::AddUnmarkedRule { .. }) {
                "add"
            } else {
                "del"
            };
            vec![
                family_flag(*family).into(),
                "rule".into(),
                verb.into(),
                "priority".into(),
                priority.to_string(),
                "not".into(),
                "fwmark".into(),
                format!("{except_mark:#x}/0xffffffff"),
                "lookup".into(),
                table.to_string(),
                "protocol".into(),
                OWN_PROTOCOL.into(),
            ]
        }
    };
    Ok(IpArguments(argv))
}

/// Observations must come from bounded `ip -j -N FAMILY rule show` output. Unknown selector fields
/// prevent an exact match. Numeric names are requested so administrator table aliases cannot mask
/// identity. JSON `not` is null/presence in iproute2, not a boolean.
pub fn exact_rule(row: &Value, table: u32, priority: u32, except_mark: u32) -> bool {
    let Some(object) = row.as_object() else {
        return false;
    };
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "priority" | "src" | "dst" | "not" | "fwmark" | "fwmask" | "table" | "protocol"
        )
    }) {
        return false;
    }
    integer(row.get("priority")) == Some(priority)
        && integer(row.get("table")) == Some(table)
        && integer(row.get("fwmark")) == Some(except_mark)
        && row.get("not").is_some_and(Value::is_null)
        && row.get("src").is_none_or(|value| value == "all")
        && row.get("dst").is_none_or(|value| value == "all")
        && row
            .get("fwmask")
            .is_none_or(|value| integer(Some(value)) == Some(u32::MAX))
        && integer(row.get("protocol")) == Some(192)
}

/// Required immediately before a rule deletion, under the helper's retained policy-allocation
/// lease. Kernel deletion treats unspecified selectors as wildcards: validating one row alone
/// cannot exclude a second rule with the same priority but additional selectors. Unknown or
/// duplicate rows at the allocated priority preserve the whole scope for explicit reconciliation.
pub fn sole_exact_rule(rows: &[Value], table: u32, priority: u32, except_mark: u32) -> bool {
    let mut found = None;
    for row in rows {
        let Some(observed_priority) = integer(row.get("priority")) else {
            return false;
        };
        if observed_priority == priority {
            if found.is_some() {
                return false;
            }
            found = Some(row);
        }
    }
    found.is_some_and(|row| exact_rule(row, table, priority, except_mark))
}

fn integer(value: Option<&Value>) -> Option<u32> {
    let value = value?;
    if let Some(value) = value.as_u64() {
        return u32::try_from(value).ok();
    }
    let value = value.as_str()?;
    if let Some(hex) = value.strip_prefix("0x") {
        u32::from_str_radix(hex, 16).ok()
    } else {
        value.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn rule_match_preserves_unknown_selectors_and_non_owned_protocol() {
        let original = json!({"priority":10000,"src":"all","not":null,"fwmark":"0xc350","table":50000,"protocol":192});
        assert!(exact_rule(&original, 50000, 10000, 50000));
        let mut other = original.clone();
        other["uidrange"] = json!({"start":1000,"end":1000});
        assert!(!exact_rule(&other, 50000, 10000, 50000));
        other = original.clone();
        other["protocol"] = json!(99);
        assert!(!exact_rule(&other, 50000, 10000, 50000));
        other = original;
        other["not"] = json!(true);
        assert!(!exact_rule(&other, 50000, 10000, 50000));
    }
    #[test]
    fn reused_interface_name_cannot_substitute_for_owned_index() {
        let operation = RouteOperation::RemoveExactInterfaceDefault {
            family: Family::Ipv4,
            table: 50000,
            interface_index: 19,
            metric: 10,
        };
        assert!(
            arguments(
                &operation,
                &OwnedLinkName {
                    index: 20,
                    name: "tun0".into()
                }
            )
            .is_err()
        );
        let argv = arguments(
            &operation,
            &OwnedLinkName {
                index: 19,
                name: "tun0".into(),
            },
        )
        .unwrap();
        assert!(argv.0.iter().any(|argument| argument == "del"));
        assert!(!argv.0.iter().any(|argument| argument == "flush"));
        assert_eq!(argv.0[0], "-4");
        let ipv6 = RouteOperation::RemoveExactInterfaceDefault {
            family: Family::Ipv6,
            table: 50000,
            interface_index: 19,
            metric: 10,
        };
        let ipv6_argv = arguments(
            &ipv6,
            &OwnedLinkName {
                index: 19,
                name: "tun0".into(),
            },
        )
        .unwrap();
        assert_eq!(ipv6_argv.0[0], "-6");
        assert_eq!(&ipv6_argv.0[1..], &argv.0[1..]);
        assert!(
            arguments(
                &ipv6,
                &OwnedLinkName {
                    index: 20,
                    name: "tun0".into()
                }
            )
            .is_err()
        );
    }
    #[test]
    fn duplicate_selector_rule_blocks_wildcard_kernel_deletion() {
        let owned = json!({"priority":10000,"src":"all","not":null,"fwmark":"0xc350","table":50000,"protocol":"192"});
        assert!(sole_exact_rule(
            std::slice::from_ref(&owned),
            50000,
            10000,
            50000
        ));
        let mut foreign = owned.clone();
        foreign["uidrange"] = json!({"start":1000,"end":1000});
        assert!(!sole_exact_rule(
            &[owned.clone(), foreign],
            50000,
            10000,
            50000
        ));
        assert!(!sole_exact_rule(
            &[owned.clone(), owned],
            50000,
            10000,
            50000
        ));
    }
}
