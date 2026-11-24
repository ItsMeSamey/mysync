//! Operation-bound ownership of the local Windows DNS Client NRPT root rule.
#[cfg(windows)]
use centeral_sdk::vpn::ClientConfiguration;
use centeral_sdk::{underlay::LeaseBinding, vpn::ClientDnsPolicy};
use serde::{Deserialize, Serialize};
use std::{io, net::Ipv4Addr};

#[cfg(windows)]
#[path = "windows_nrpt_native.rs"]
mod native;
#[cfg(windows)]
pub use native::{WINDOWS_NRPT_WORK_BUDGET, WindowsDnsAbsent, WindowsDnsEffective, WindowsNrpt};

const DISPLAY_NAME: &str = "Centeral VPN DNS";
const TAG_PREFIX: &str = "Centeral-NRPT-v1-";
const ROOT: &str = ".";
const ENCODING: &str = "Punycode";

fn unverified() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "original Windows DNS policy is unverified",
    )
}

fn withheld() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "effective Windows DNS policy cannot be preserved",
    )
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    policy: ClientDnsPolicy,
    servers: Vec<Ipv4Addr>,
}

impl Plan {
    #[cfg(windows)]
    fn from_configuration(configuration: &ClientConfiguration) -> io::Result<Self> {
        configuration.validate().map_err(|_| withheld())?;
        if configuration.network.ipv6.is_some() {
            return Err(withheld());
        }
        let servers = configuration
            .network
            .dns
            .iter()
            .copied()
            .map(|address| match address {
                std::net::IpAddr::V4(address) => Ok(address),
                _ => Err(withheld()),
            })
            .collect::<io::Result<Vec<_>>>()?;
        let plan = Self {
            policy: configuration.dns_policy,
            servers,
        };
        if !plan.is_valid() {
            return Err(withheld());
        }
        Ok(plan)
    }

    fn is_valid(&self) -> bool {
        (1..=8).contains(&self.servers.len())
            && self.servers.iter().enumerate().all(|(i, server)| {
                !server.is_unspecified()
                    && !server.is_broadcast()
                    && !server.is_loopback()
                    && !server.is_multicast()
                    && !self.servers[..i].contains(server)
            })
    }

    fn matches_servers(&self, observed: &[String]) -> bool {
        self.servers.len() == observed.len()
            && self.servers.iter().zip(observed).all(|(expected, server)| {
                server.parse::<Ipv4Addr>().ok().as_ref() == Some(expected)
            })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Flags {
    da: Option<bool>,
    da_security: Option<bool>,
    dnssec: Option<bool>,
    dnssec_validation: Option<bool>,
    dnssec_security: Option<bool>,
    da_servers: Vec<String>,
    da_proxy_type: String,
    da_proxy: String,
    da_encryption: String,
    dnssec_encryption: String,
    da_ca: String,
    dnssec_ca: String,
}

impl Flags {
    fn plain(&self) -> bool {
        [
            self.da,
            self.da_security,
            self.dnssec,
            self.dnssec_validation,
            self.dnssec_security,
        ]
        .into_iter()
        .all(|value| value != Some(true))
            && self.da_servers.is_empty()
            && self.da_proxy.is_empty()
            && matches!(self.da_proxy_type.as_str(), "" | "UseDefault" | "NoProxy")
            && matches!(self.da_encryption.as_str(), "" | "None")
            && matches!(self.dnssec_encryption.as_str(), "" | "None")
            && self.da_ca.is_empty()
            && self.dnssec_ca.is_empty()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct LocalRule {
    name: String,
    comment: String,
    display: String,
    version: u32,
    namespaces: Vec<String>,
    servers: Vec<String>,
    encoding: String,
    flags: Flags,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct EffectiveRule {
    namespace: String,
    servers: Vec<String>,
    encoding: String,
    query: String,
    fallback: String,
    flags: Flags,
}

fn generated_name(value: &str) -> bool {
    let Some(body) = value
        .strip_prefix('{')
        .and_then(|value| value.strip_suffix('}'))
    else {
        return false;
    };
    body.len() == 36
        && body.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn standard_namespace(value: &str) -> bool {
    let name = value.strip_prefix('.').unwrap_or(value);
    // Exclude prefix, subnet, catch-all and ambiguous selectors.
    name.len() <= 253
        && name.contains('.')
        && name.parse::<std::net::IpAddr>().is_err()
        && name.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn split_baseline(plan: &Plan, mut policy: Vec<EffectiveRule>) -> io::Result<Vec<EffectiveRule>> {
    if plan.policy == ClientDnsPolicy::ExitOnly && !policy.is_empty() {
        return Err(withheld());
    }
    // Root and unknown selector types can conflict. Preserve recognizable
    // FQDN/suffix entries, including exemptions and secure split policies.
    if policy.iter().any(|row| !standard_namespace(&row.namespace)) {
        return Err(withheld());
    }
    policy.sort_by_key(|row| row.namespace.to_ascii_lowercase());
    if policy
        .windows(2)
        .any(|rows| rows[0].namespace.eq_ignore_ascii_case(&rows[1].namespace))
    {
        return Err(withheld());
    }
    Ok(policy)
}

fn verify_effective(
    plan: &Plan,
    baseline: &[EffectiveRule],
    policy: Vec<EffectiveRule>,
) -> io::Result<()> {
    let (roots, foreign): (Vec<_>, Vec<_>) = policy
        .into_iter()
        .partition(|entry| entry.namespace == ROOT);
    let [root] = roots.as_slice() else {
        return Err(withheld());
    };
    // MS-GPNRPT 2.2.1.2 defines these as LLMNR/NetBIOS behavior. This
    // receipt covers Windows DNS Client DNS queries only.
    if !plan.matches_servers(&root.servers)
        || !root.flags.plain()
        || !matches!(root.query.as_str(), "" | "Disable" | "QueryBoth")
        || !matches!(
            root.fallback.as_str(),
            "" | "Disable" | "FallbackSecure" | "FallbackPrivate" | "FallbackUnsecure"
        )
        || !matches!(root.encoding.as_str(), "" | ENCODING)
        || split_baseline(plan, foreign)? != baseline
    {
        return Err(withheld());
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ProcessStamp {
    pid: u32,
    birth: u64,
    sid: Vec<u8>,
}

impl ProcessStamp {
    fn valid(&self) -> bool {
        self.pid > 4 && self.birth > 0 && (8..=68).contains(&self.sid.len())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RemovalResult {
    NotSubmitted,
    Completed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Phase {
    Prepared,
    Issued(ProcessStamp),
    NotSubmitted,
    Known(String),
    // Previously staged source could record a removal without a worker stamp.
    Removing(String),
    RemovePrepared {
        name: String,
        attempt: u64,
    },
    RemoveIssued {
        name: String,
        attempt: u64,
        worker: ProcessStamp,
    },
    RemoveObserved {
        name: String,
        attempt: u64,
        result: RemovalResult,
    },
    Retired(Option<String>),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    binding: LeaseBinding,
    plan: Plan,
    helper: ProcessStamp,
    digest: [u8; 32],
    tag: String,
    baseline: Vec<EffectiveRule>,
    phase: Phase,
}

impl Record {
    fn valid_shape(&self) -> bool {
        self.version == 1
            && self.binding.is_valid()
            && self.plan.is_valid()
            && self.helper.valid()
            && self.tag.strip_prefix(TAG_PREFIX).is_some_and(|body| {
                body.len() == 48
                    && body
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            && split_baseline(&self.plan, self.baseline.clone())
                .is_ok_and(|sorted| sorted == self.baseline)
            && match &self.phase {
                Phase::Prepared | Phase::NotSubmitted | Phase::Retired(None) => true,
                Phase::Issued(worker) => {
                    worker.valid() && worker.sid == self.helper.sid && worker != &self.helper
                }
                Phase::Known(name) | Phase::Removing(name) | Phase::Retired(Some(name)) => {
                    generated_name(name)
                }
                Phase::RemovePrepared { name, attempt }
                | Phase::RemoveObserved { name, attempt, .. } => {
                    generated_name(name) && *attempt != 0
                }
                Phase::RemoveIssued {
                    name,
                    attempt,
                    worker,
                } => {
                    generated_name(name)
                        && *attempt != 0
                        && worker.valid()
                        && worker.sid == self.helper.sid
                        && worker != &self.helper
                }
            }
    }

    fn matches(&self, rule: &LocalRule) -> bool {
        generated_name(&rule.name)
            && rule.comment == self.tag
            && rule.display == DISPLAY_NAME
            && rule.version == 2
            && rule.namespaces == [ROOT]
            && self.plan.matches_servers(&rule.servers)
            && rule.encoding == ENCODING
            && rule.flags.plain()
    }

    fn observation<'a>(&self, rules: &'a [LocalRule]) -> io::Result<Option<&'a LocalRule>> {
        let expected = match &self.phase {
            Phase::Known(name)
            | Phase::Removing(name)
            | Phase::Retired(Some(name))
            | Phase::RemovePrepared { name, .. }
            | Phase::RemoveIssued { name, .. }
            | Phase::RemoveObserved { name, .. } => Some(name),
            Phase::Prepared | Phase::Issued(_) | Phase::NotSubmitted | Phase::Retired(None) => None,
        };
        let mut candidates = rules.iter().filter(|rule| {
            rule.comment == self.tag
                || expected.is_some_and(|name| rule.name.eq_ignore_ascii_case(name))
        });
        match (candidates.next(), candidates.next()) {
            (None, None) => Ok(None),
            (Some(rule), None)
                if self.matches(rule)
                    && expected.is_none_or(|name| rule.name.eq_ignore_ascii_case(name)) =>
            {
                Ok(Some(rule))
            }
            _ => Err(unverified()),
        }
    }

    fn successor(&self, next: &Self) -> bool {
        if matches!(self.phase, Phase::Retired(_)) && matches!(next.phase, Phase::Prepared) {
            return self.binding.operation_id != next.binding.operation_id && self.tag != next.tag;
        }
        let mut expected = self.clone();
        expected.phase = next.phase.clone();
        expected == *next
            && match (&self.phase, &next.phase) {
                (Phase::Prepared, Phase::Issued(_) | Phase::Retired(None))
                | (Phase::Issued(_), Phase::Known(_) | Phase::NotSubmitted)
                | (Phase::NotSubmitted, Phase::Retired(None)) => true,
                (Phase::Known(old), Phase::RemovePrepared { name, attempt: 1 }) => old == name,
                (
                    Phase::RemovePrepared {
                        name: old,
                        attempt: a,
                    },
                    Phase::RemoveIssued {
                        name, attempt: b, ..
                    },
                )
                | (
                    Phase::RemoveIssued {
                        name: old,
                        attempt: a,
                        ..
                    },
                    Phase::RemoveObserved {
                        name, attempt: b, ..
                    },
                ) => old == name && a == b,
                (
                    Phase::RemoveIssued {
                        name: old,
                        attempt: a,
                        ..
                    }
                    | Phase::RemoveObserved {
                        name: old,
                        attempt: a,
                        ..
                    },
                    Phase::RemovePrepared { name, attempt: b },
                ) => old == name && a.checked_add(1) == Some(*b),
                (
                    Phase::Known(old)
                    | Phase::Removing(old)
                    | Phase::RemovePrepared { name: old, .. }
                    | Phase::RemoveIssued { name: old, .. }
                    | Phase::RemoveObserved { name: old, .. },
                    Phase::Retired(Some(new)),
                ) => old == new,
                _ => false,
            }
    }
}

/// A previous command must be terminal before considering a new attempt. An
/// exact matching original is the only target eligible for the next attempt.
fn removal_preparation(
    record: &Record,
    rules: &[LocalRule],
    previous_terminal: bool,
) -> io::Result<Option<Record>> {
    if !previous_terminal {
        return Err(unverified());
    }
    if record.observation(rules)?.is_none() {
        return Ok(None);
    }
    let (name, attempt) = match &record.phase {
        Phase::Known(name) => (name, 1),
        Phase::RemovePrepared { name, attempt } => (name, *attempt),
        Phase::RemoveIssued { name, attempt, .. } | Phase::RemoveObserved { name, attempt, .. } => {
            (name, attempt.checked_add(1).ok_or_else(unverified)?)
        }
        _ => return Err(unverified()),
    };
    let mut prepared = record.clone();
    prepared.phase = Phase::RemovePrepared {
        name: name.clone(),
        attempt,
    };
    Ok(Some(prepared))
}

fn check_current(current: &impl Fn() -> bool) -> io::Result<()> {
    if !current() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn release_removal_marker(
    writer: &mut impl io::Write,
    tag: &str,
    current: &impl Fn() -> bool,
    attempted: &mut bool,
) -> io::Result<()> {
    check_current(current)?;
    // Even a failed write can have made the marker visible to the worker.
    *attempted = true;
    writeln!(writer, "{tag}")
}

fn valid_local_scope(account: &str, app: &str) -> bool {
    account.len() == 64
        && account.bytes().all(|byte| byte.is_ascii_hexdigit())
        && matches!(
            app,
            "com.smallthingz.centeral.network" | "com.smallthingz.centeral.network.qa"
        )
}

fn in_local_scope(binding: &LeaseBinding, account: &str, app: &str) -> bool {
    binding.account_id.eq_ignore_ascii_case(account) && binding.owner_app_id == app
}

fn activation_record_is_owned(
    previous: Option<&Record>,
    binding: &LeaseBinding,
    helper: &ProcessStamp,
) -> bool {
    may_issue(previous, binding)
        || previous.is_some_and(|record| {
            record.binding == *binding
                && record.helper == *helper
                && matches!(
                    record.phase,
                    Phase::Prepared | Phase::Issued(_) | Phase::Known(_)
                )
        })
}

fn may_issue(previous: Option<&Record>, binding: &LeaseBinding) -> bool {
    previous.is_none_or(|old| {
        old.binding.operation_id != binding.operation_id && matches!(old.phase, Phase::Retired(_))
    })
}

fn current_local<'a>(record: &Record, rules: &'a [LocalRule]) -> io::Result<&'a LocalRule> {
    let original = record.observation(rules)?.ok_or_else(unverified)?;
    if rules
        .iter()
        .any(|row| row.name != original.name && row.namespaces.iter().any(|value| value == ROOT))
    {
        return Err(unverified());
    }
    Ok(original)
}

fn verify_absence(
    record: &Record,
    before: &[LocalRule],
    policy: &[EffectiveRule],
    after: &[LocalRule],
) -> io::Result<()> {
    let may_have_applied = !matches!(
        record.phase,
        Phase::Prepared | Phase::NotSubmitted | Phase::Retired(None)
    );
    if matches!(record.phase, Phase::Issued(_))
        || record.observation(before)?.is_some()
        || (may_have_applied && policy.iter().any(|row| row.namespace == ROOT))
        || record.observation(after)?.is_some()
    {
        return Err(unverified());
    }
    Ok(())
}

#[cfg(test)]
#[path = "windows_nrpt_tests.rs"]
mod tests;
