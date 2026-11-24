//! Immutable Linux underlay DNS routing policy; no resolver or DNS configuration calls.
#![forbid(unsafe_code)]

use std::{
    fs::File,
    io,
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::Arc,
};

pub const MAX_SCOPES: usize = 32;
pub const MAX_SERVERS: usize = 64;
pub const MAX_DOMAINS: usize = 128;

/// Open original sysfs directory pins its inode across deletion/recreation.
/// Every socket is additionally bound to this exact interface index before use.
#[derive(Clone, Debug)]
pub struct LinkIdentity {
    pub ifindex: u32,
    pub name: String,
    device: u64,
    inode: u64,
    _directory: Arc<File>,
}
impl PartialEq for LinkIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.ifindex == other.ifindex
            && self.name == other.name
            && self.device == other.device
            && self.inode == other.inode
    }
}
impl Eq for LinkIdentity {}
impl LinkIdentity {
    pub fn read(ifindex: u32, name: &str) -> io::Result<Self> {
        if ifindex == 0
            || name.is_empty()
            || name.len() > 15
            || name.contains('/')
            || name.contains('\0')
            || name == "."
            || name == ".."
        {
            return Err(invalid("Invalid original DNS link identity"));
        }
        let path = PathBuf::from("/sys/class/net").join(name);
        let directory = File::open(&path)?;
        let metadata = directory.metadata()?;
        let observed: u32 = std::fs::read_to_string(path.join("ifindex"))?
            .trim()
            .parse()
            .map_err(|_| invalid("Invalid kernel interface index"))?;
        if observed != ifindex {
            return Err(invalid("Original DNS link index changed"));
        }
        let value = Self {
            ifindex,
            name: name.into(),
            device: metadata.dev(),
            inode: metadata.ino(),
            _directory: Arc::new(directory),
        };
        value.check()?;
        Ok(value)
    }
    pub fn find(ifindex: u32) -> io::Result<Self> {
        for (count, entry) in std::fs::read_dir("/sys/class/net")?.enumerate() {
            if count >= 256 {
                return Err(invalid("Kernel link inventory exceeds limit"));
            }
            let entry = entry?;
            let Ok(value) = std::fs::read_to_string(entry.path().join("ifindex")) else {
                continue;
            };
            if value.trim().parse::<u32>().ok() == Some(ifindex) {
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| invalid("Non-UTF8 link name"))?;
                return Self::read(ifindex, &name);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Original DNS link is absent",
        ))
    }
    pub fn check(&self) -> io::Result<()> {
        let path = PathBuf::from("/sys/class/net").join(&self.name);
        let metadata = std::fs::metadata(&path)?;
        let index = std::fs::read_to_string(path.join("ifindex"))?;
        if metadata.dev() != self.device
            || metadata.ino() != self.inode
            || index.trim().parse::<u32>().ok() != Some(self.ifindex)
        {
            return Err(invalid("Original DNS link generation changed"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutingDomain {
    pub suffix: String,
    pub route_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsScope {
    /// None is the Manager's explicit system-wide scope, never fallback DNS.
    pub link: Option<LinkIdentity>,
    pub object_path: Option<String>,
    pub servers: Vec<SocketAddr>,
    pub server_names: Vec<String>,
    pub domains: Vec<RoutingDomain>,
    pub default_route: bool,
    /// Retained even for unsupported scopes; unrelated split domains do not
    /// disable working public DNS, and matching names never leak to another scope.
    pub dns_over_tls: String,
    pub dnssec: String,
}
impl DnsScope {
    pub fn ifindex(&self) -> u32 {
        self.link.as_ref().map_or(0, |link| link.ifindex)
    }
    fn plaintext_supported(&self) -> bool {
        matches!(self.dns_over_tls.as_str(), "no" | "opportunistic") && self.dnssec == "no"
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsRoutingPolicy {
    pub resolver_owner: String,
    pub scopes: Vec<DnsScope>,
}
#[derive(Clone, Debug)]
pub struct DnsEndpoint {
    pub address: SocketAddr,
    pub link: Option<LinkIdentity>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryRoute {
    pub name: String,
    pub servers: Vec<usize>,
}

impl DnsRoutingPolicy {
    pub fn validate(&self) -> io::Result<()> {
        if self.resolver_owner.is_empty()
            || self.scopes.is_empty()
            || self.scopes.len() > MAX_SCOPES
        {
            return Err(invalid("No bounded original DNS policy is available"));
        }
        let mut count = 0;
        let mut domains = 0;
        for (scope_index, scope) in self.scopes.iter().enumerate() {
            if self.scopes[..scope_index]
                .iter()
                .any(|old| old.ifindex() == scope.ifindex())
            {
                return Err(invalid("Duplicate DNS scope"));
            }
            count += scope.servers.len();
            domains += scope.domains.len();
            if scope.server_names.len() != scope.servers.len() {
                return Err(invalid(
                    "DNS endpoint names do not match their server bindings",
                ));
            }
            for (index, server) in scope.servers.iter().enumerate() {
                if server.port() == 0
                    || server.ip().is_unspecified()
                    || server.ip().is_multicast()
                    || server.ip().is_loopback()
                    || scope.servers[..index].contains(server)
                {
                    return Err(invalid("Invalid or recursive underlay DNS endpoint"));
                }
            }
            for domain in &scope.domains {
                if normalize_domain(&domain.suffix)? != domain.suffix {
                    return Err(invalid("Noncanonical DNS routing domain"));
                }
            }
        }
        if count == 0 || count > MAX_SERVERS || domains > MAX_DOMAINS {
            return Err(invalid(
                "DNS policy bounds exceeded or no upstream configured",
            ));
        }
        Ok(())
    }
    pub fn endpoints(&self) -> Vec<DnsEndpoint> {
        self.scopes
            .iter()
            .flat_map(|scope| {
                scope.servers.iter().map(|address| DnsEndpoint {
                    address: *address,
                    link: scope.link.clone(),
                })
            })
            .collect()
    }
    pub fn check_links(&self) -> io::Result<()> {
        for scope in &self.scopes {
            if let Some(link) = &scope.link {
                link.check()?;
            }
        }
        Ok(())
    }
    /// A numeric host DNS grant cannot encode split-domain/interface routing.
    /// Export only an actual single upstream scope with a default/root route.
    pub fn host_ipv4_servers(&self) -> io::Result<Vec<Ipv4Addr>> {
        self.validate()?;
        if self.scopes.len() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Hosting this split DNS policy requires a scoped DNS proxy",
            ));
        }
        let scope = &self.scopes[0];
        if !scope.plaintext_supported()
            || !(scope.ifindex() == 0
                || scope.default_route
                || scope.domains.iter().any(|domain| domain.suffix == "."))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "The OS DNS scope has no representable default DNS service",
            ));
        }
        let mut result = Vec::new();
        for server in &scope.servers {
            let SocketAddr::V4(server) = server else {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "The current host backend requires IPv4 DNS service",
                ));
            };
            if server.port() != 53 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "The configured DNS service uses a nonstandard port",
                ));
            }
            if !result.contains(server.ip()) {
                result.push(*server.ip());
            }
        }
        if result.is_empty() {
            return Err(invalid("No usable OS DNS service is configured"));
        }
        Ok(result)
    }
    /// Search expansion is limited to single-label input. Explicit multi-label
    /// names are routed as given; an unrelated private suffix is never appended.
    pub fn query_plan(&self, host: &str) -> io::Result<Vec<QueryRoute>> {
        let absolute = host.ends_with('.');
        let name = normalize_domain(host)?;
        if name == "." {
            return Err(invalid("Cannot resolve the DNS root as a host"));
        }
        if !name.contains('.') && !absolute {
            let mut plans = Vec::new();
            let mut last_error = None;
            for scope in &self.scopes {
                for domain in &scope.domains {
                    if domain.route_only || domain.suffix == "." {
                        continue;
                    }
                    let expanded = format!("{name}.{}", domain.suffix);
                    if plans.iter().any(|plan: &QueryRoute| plan.name == expanded) {
                        continue;
                    }
                    match self.select(&expanded) {
                        Ok(servers) => plans.push(QueryRoute {
                            servers,
                            name: expanded,
                        }),
                        Err(error) => last_error = Some(error),
                    }
                }
            }
            if plans.is_empty() {
                if let Some(error) = last_error {
                    return Err(error);
                }
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "No configured search domain for this single-label name",
                ));
            }
            return Ok(plans);
        }
        Ok(vec![QueryRoute {
            servers: self.select(&name)?,
            name,
        }])
    }
    /// Longest suffix wins across BOTH routing and search domains. Default-route
    /// scopes plus explicit global servers apply only when no routing domain matches.
    pub fn select(&self, host: &str) -> io::Result<Vec<usize>> {
        let host = normalize_domain(host)?;
        let best = self
            .scopes
            .iter()
            .flat_map(|scope| &scope.domains)
            .filter(|domain| suffix_matches(&host, &domain.suffix))
            .map(|domain| labels(&domain.suffix))
            .max();
        let local = host == "local" || host.ends_with(".local");
        if local && best.unwrap_or(0) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "This local name requires multicast DNS or an explicit DNS routing domain",
            ));
        }
        let mut selected = Vec::new();
        let mut offset = 0;
        for scope in &self.scopes {
            let eligible = if let Some(best) = best {
                scope.domains.iter().any(|domain| {
                    suffix_matches(&host, &domain.suffix) && labels(&domain.suffix) == best
                })
            } else {
                scope.ifindex() == 0 || scope.default_route
            };
            if eligible && !scope.servers.is_empty() {
                if !scope.plaintext_supported() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Selected OS DNS scope requires DNSSEC validation or strict DNS over TLS",
                    ));
                }
                selected.extend(offset..offset + scope.servers.len());
            }
            offset += scope.servers.len();
        }
        if selected.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "No configured OS DNS server serves this routing domain",
            ));
        }
        Ok(selected)
    }
    /// Numeric policy fixture; production uses the discovered OS policy.
    #[cfg(test)]
    pub fn explicit(servers: Vec<SocketAddr>) -> io::Result<Self> {
        let policy = Self {
            resolver_owner: "explicit-user-configuration".into(),
            scopes: vec![DnsScope {
                link: None,
                object_path: None,
                server_names: vec![String::new(); servers.len()],
                servers,
                domains: Vec::new(),
                default_route: true,
                dns_over_tls: "no".into(),
                dnssec: "no".into(),
            }],
        };
        policy.validate()?;
        Ok(policy)
    }
}

pub fn normalize_domain(value: &str) -> io::Result<String> {
    if value == "." {
        return Ok(".".into());
    }
    let value = value
        .strip_suffix('.')
        .unwrap_or(value)
        .to_ascii_lowercase();
    if value.is_empty()
        || value.len() > 253
        || !value.is_ascii()
        || value.split('.').any(|part| {
            part.is_empty()
                || part.len() > 63
                || part.starts_with('-')
                || part.ends_with('-')
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        })
    {
        return Err(invalid("Unsupported DNS domain syntax"));
    }
    Ok(value)
}
fn suffix_matches(name: &str, domain: &str) -> bool {
    domain == "."
        || name == domain
        || name
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}
fn labels(domain: &str) -> usize {
    if domain == "." {
        0
    } else {
        domain.split('.').count()
    }
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scope(server: &str, domains: &[(&str, bool)], default_route: bool) -> DnsScope {
        DnsScope {
            link: None,
            object_path: None,
            servers: vec![server.parse().unwrap()],
            server_names: vec![String::new()],
            domains: domains
                .iter()
                .map(|(name, route)| RoutingDomain {
                    suffix: (*name).into(),
                    route_only: *route,
                })
                .collect(),
            default_route,
            dns_over_tls: "no".into(),
            dnssec: "no".into(),
        }
    }
    // Pure selector fixtures exercise routes without opening host link handles.
    #[test]
    fn longest_suffix_does_not_leak_to_unrelated_or_global_servers() {
        let policy = DnsRoutingPolicy {
            resolver_owner: ":1.2".into(),
            scopes: vec![
                scope("192.0.2.1:53", &[(".", true)], true),
                scope("192.0.2.2:53", &[("internal.example", false)], false),
                scope("192.0.2.3:53", &[("dev.internal.example", true)], false),
                scope("192.0.2.4:53", &[("dev.internal.example", false)], false),
            ],
        };
        assert_eq!(policy.select("a.dev.internal.example").unwrap(), vec![2, 3]);
        assert_eq!(policy.select("a.internal.example").unwrap(), vec![1]);
        assert_eq!(policy.select("notinternal.example").unwrap(), vec![0]);
        assert_eq!(policy.select("public.example").unwrap(), vec![0]);
    }
    #[test]
    fn search_is_single_label_only_and_root_does_not_route_local() {
        let policy = DnsRoutingPolicy {
            resolver_owner: ":1.2".into(),
            scopes: vec![
                scope("192.0.2.1:53", &[(".", true)], true),
                scope("192.0.2.2:53", &[("office.example", false)], false),
            ],
        };
        assert_eq!(
            policy.query_plan("printer").unwrap()[0].name,
            "printer.office.example"
        );
        assert_eq!(
            policy.query_plan("printer.other").unwrap()[0].name,
            "printer.other"
        );
        assert!(policy.select("printer.local").is_err());
    }
    #[test]
    fn unsupported_private_policy_does_not_disable_unrelated_public_route() {
        let mut private = scope("192.0.2.2:53", &[("internal.example", true)], false);
        private.dns_over_tls = "yes".into();
        let policy = DnsRoutingPolicy {
            resolver_owner: ":1.2".into(),
            scopes: vec![scope("192.0.2.1:53", &[(".", true)], true), private],
        };
        assert_eq!(policy.select("public.example").unwrap(), vec![0]);
        assert_eq!(
            policy.select("secret.internal.example").unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}
