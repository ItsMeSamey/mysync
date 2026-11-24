//! Mesh-only resolved ownership. The exit lease and its root-domain policy are unchanged.
use super::{DnsFailure, DnsState, OwnedLink, current_owner, failure, write_failure};
use crate::mesh_helper::dns_codec::zone;
use std::{net::SocketAddrV4, sync::Arc};
use tokio::task::JoinHandle;
use tun_rs::AsyncDevice;
use zbus::proxy::{Builder, CacheProperties};
use zbus::{Connection, Proxy};

type Result<T> = std::result::Result<T, DnsFailure>;
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct Values {
    dns: Vec<(i32, Vec<u8>, u16, String)>,
    domains: Vec<(String, bool)>,
    default_route: bool,
    tls: String,
    dnssec: String,
}
impl Values {
    fn desired(endpoint: SocketAddrV4, domain: &str) -> Self {
        Self {
            dns: vec![(
                2,
                endpoint.ip().octets().to_vec(),
                endpoint.port(),
                String::new(),
            )],
            domains: vec![(domain.into(), true)],
            default_route: false,
            tls: "no".into(),
            dnssec: "no".into(),
        }
    }
}
#[derive(Clone)]
struct Context {
    link: OwnedLink,
    connection: Connection,
    owner: String,
    initial: Values,
    expected: Values,
    reverted: bool,
    restore_step: u8,
}
struct Completion {
    context: Option<Context>,
    result: Result<()>,
}
#[must_use = "retain original DNS task and TUN until cleanup is acknowledged and read back"]
pub(crate) struct MeshLease {
    link: OwnedLink,
    endpoint: SocketAddrV4,
    domain: String,
    context: Option<Context>,
    operation: Option<JoinHandle<Completion>>,
    state: DnsState,
    last: Option<Result<()>>,
}
impl MeshLease {
    pub(crate) fn new(
        device: Arc<AsyncDevice>,
        account: [u8; 32],
        endpoint: SocketAddrV4,
    ) -> std::result::Result<Self, String> {
        if account == [0; 32]
            || *endpoint.ip() != std::net::Ipv4Addr::LOCALHOST
            || endpoint.port() < 1024
        {
            return Err("invalid mesh DNS endpoint/account".into());
        }
        let index = i32::try_from(device.if_index().map_err(|e| e.to_string())?)
            .map_err(|_| "invalid DNS link index")?;
        let name = device.name().map_err(|e| e.to_string())?;
        if index <= 0
            || name.is_empty()
            || name.len() > 15
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return Err("invalid original mesh DNS link".into());
        }
        let link = OwnedLink {
            device,
            index,
            name,
        };
        link.check(true)?;
        Ok(Self {
            link,
            endpoint,
            domain: zone(&account),
            context: None,
            operation: None,
            state: DnsState::Untouched,
            last: None,
        })
    }
    pub(crate) async fn prepare(&mut self) -> Result<()> {
        if self.pending() || self.state != DnsState::Untouched || self.context.is_some() {
            return Err(failure(
                "original mesh DNS preflight already consumed",
                self.state.clone(),
            ));
        }
        self.context = Some(discover(self.link.clone(), &self.domain).await?);
        Ok(())
    }
    pub(crate) fn journal(&self) -> serde_json::Value {
        match &self.context {
            Some(c) => {
                serde_json::json!({"owner":c.owner,"ifindex":c.link.index,"ifname":c.link.name,
                "endpoint":self.endpoint.to_string(),"domain":self.domain(),"initial":c.initial,
                "expected":c.expected,"reverted":c.reverted,"restore_step":c.restore_step,"state":format!("{:?}",self.state)})
            }
            None => {
                serde_json::json!({"endpoint":self.endpoint.to_string(),"domain":self.domain(),"state":format!("{:?}",self.state)})
            }
        }
    }
    pub(crate) fn domain(&self) -> &str {
        &self.domain
    }
    pub(crate) fn state(&self) -> &DnsState {
        &self.state
    }
    pub(crate) fn pending(&self) -> bool {
        self.operation.is_some()
    }
    pub(crate) fn closed(&self) -> bool {
        !self.pending() && matches!(self.state, DnsState::Untouched | DnsState::Reverted)
    }
    pub(crate) fn start(&mut self) -> std::result::Result<(), String> {
        if self.pending() || self.state != DnsState::Untouched {
            return Err("original DNS configuration already started".into());
        }
        self.link.check(true)?;
        let context = self.context.clone().ok_or("DNS preflight missing")?;
        let (endpoint, domain) = (self.endpoint, self.domain.clone());
        self.state = DnsState::Configuring;
        self.last = None;
        self.operation = Some(tokio::spawn(async move {
            configure(context, endpoint, domain).await
        }));
        Ok(())
    }
    pub(crate) fn start_revert(&mut self) -> std::result::Result<(), String> {
        if self.pending() || !matches!(self.state, DnsState::Configured | DnsState::CleanupRequired)
        {
            return Err("DNS operation pending or ambiguous; retain original owner".into());
        }
        let context = self.context.clone().ok_or("original DNS context absent")?;
        self.state = DnsState::Reverting;
        self.last = None;
        self.operation = Some(tokio::spawn(async move { revert(context).await }));
        Ok(())
    }
    /// Cancelling this borrowed wait does not drop the operation or its original link.
    pub(crate) async fn wait(&mut self) -> Result<()> {
        let Some(completion) = join_original(&mut self.operation).await else {
            return self
                .last
                .clone()
                .unwrap_or_else(|| Err(failure("DNS operation not started", self.state.clone())));
        };
        let result = match completion {
            Ok(done) => {
                self.context = done.context;
                done.result
            }
            Err(error) => Err(failure(
                format!("original mesh DNS task failed: {error}"),
                DnsState::Ambiguous,
            )),
        };
        self.state = match &result {
            Ok(()) if self.context.as_ref().is_some_and(|c| c.reverted) => DnsState::Reverted,
            Ok(()) => DnsState::Configured,
            Err(error) => error.state.clone(),
        };
        self.last = Some(result.clone());
        result
    }
    /// Point-in-time check, not a permanent resolver pin.
    pub(crate) async fn validate(&self) -> std::result::Result<(), String> {
        if self.pending() || self.state != DnsState::Configured {
            return Err("mesh DNS not settled".into());
        }
        let context = self
            .context
            .as_ref()
            .ok_or("original mesh DNS context absent")?;
        check(context, false).await.map_err(|e| e.reason)?;
        let own = link_proxy(context).await.map_err(|e| e.to_string())?;
        if values(&own).await.map_err(|e| e.to_string())? != context.expected {
            return Err("mesh DNS settings changed".into());
        }
        let manager = manager(context).await.map_err(|e| e.to_string())?;
        let domains: Vec<(i32, String, bool)> = manager
            .get_property("Domains")
            .await
            .map_err(|e| e.to_string())?;
        if conflicts(context.link.index, &self.domain, &domains) {
            return Err("mesh DNS domain owner changed".into());
        }
        check(context, false).await.map_err(|e| e.reason)
    }
}
async fn join_original(
    task: &mut Option<JoinHandle<Completion>>,
) -> Option<std::result::Result<Completion, tokio::task::JoinError>> {
    let completion = task.as_mut()?.await;
    task.take();
    Some(completion)
}
fn conflicts(index: i32, own: &str, domains: &[(i32, String, bool)]) -> bool {
    domains.iter().any(|(link, name, _)| {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        *link != index
            && !name.is_empty()
            && (name == own
                || name.ends_with(&format!(".{own}"))
                || own.ends_with(&format!(".{name}")))
    })
}
async fn proxy(
    connection: &Connection,
    owner: String,
    path: String,
    interface: &'static str,
) -> zbus::Result<Proxy<'static>> {
    Builder::<Proxy<'static>>::new(connection)
        .destination(owner)?
        .path(path)?
        .interface(interface)?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}
async fn manager(context: &Context) -> zbus::Result<Proxy<'static>> {
    proxy(
        &context.connection,
        context.owner.clone(),
        super::MANAGER_PATH.into(),
        "org.freedesktop.resolve1.Manager",
    )
    .await
}
async fn link_proxy(context: &Context) -> zbus::Result<Proxy<'static>> {
    let manager = manager(context).await?;
    let path: zbus::zvariant::OwnedObjectPath =
        manager.call("GetLink", &(context.link.index,)).await?;
    proxy(
        &context.connection,
        context.owner.clone(),
        path.to_string(),
        "org.freedesktop.resolve1.Link",
    )
    .await
}
async fn values(link: &Proxy<'_>) -> zbus::Result<Values> {
    Ok(Values {
        dns: link.get_property("DNSEx").await?,
        domains: link.get_property("Domains").await?,
        default_route: link.get_property("DefaultRoute").await?,
        tls: link.get_property("DNSOverTLS").await?,
        dnssec: link.get_property("DNSSEC").await?,
    })
}
async fn check(context: &Context, down: bool) -> Result<()> {
    let dirty = |e: String| failure(e, DnsState::CleanupRequired);
    context.link.check(down).map_err(dirty)?;
    if current_owner(&context.connection)
        .await
        .map_err(|e| dirty(e.to_string()))?
        != context.owner
    {
        return Err(dirty("original resolved owner changed".into()));
    }
    let mode: String = manager(context)
        .await
        .map_err(|e| dirty(e.to_string()))?
        .get_property("ResolvConfMode")
        .await
        .map_err(|e| dirty(e.to_string()))?;
    if mode != "stub" {
        return Err(dirty("normal system stub DNS is unavailable".into()));
    }
    Ok(())
}
async fn discover(link: OwnedLink, domain: &str) -> Result<Context> {
    let untouched = |e: String| failure(e, DnsState::Untouched);
    let connection = Connection::system()
        .await
        .map_err(|e| untouched(e.to_string()))?;
    let owner = current_owner(&connection)
        .await
        .map_err(|e| untouched(e.to_string()))?;
    let initial_manager = proxy(
        &connection,
        owner.clone(),
        super::MANAGER_PATH.into(),
        "org.freedesktop.resolve1.Manager",
    )
    .await
    .map_err(|e| untouched(e.to_string()))?;
    let path: zbus::zvariant::OwnedObjectPath = initial_manager
        .call("GetLink", &(link.index,))
        .await
        .map_err(|e| untouched(e.to_string()))?;
    let own = proxy(
        &connection,
        owner.clone(),
        path.to_string(),
        "org.freedesktop.resolve1.Link",
    )
    .await
    .map_err(|e| untouched(e.to_string()))?;
    // Read extended properties and method support before the first write.
    let initial = values(&own).await.map_err(|e| untouched(e.to_string()))?;
    let introspection = proxy(
        &connection,
        owner.clone(),
        super::MANAGER_PATH.into(),
        "org.freedesktop.DBus.Introspectable",
    )
    .await
    .map_err(|e| untouched(e.to_string()))?;
    let xml: String = introspection
        .call("Introspect", &())
        .await
        .map_err(|e| untouched(e.to_string()))?;
    if !xml.contains("name=\"SetLinkDNSEx\"")
        || !initial.dns.is_empty()
        || !initial.domains.is_empty()
    {
        return Err(untouched(
            "port-bearing DNS unsupported or original link already configured".into(),
        ));
    }
    let routes: Vec<(i32, String, bool)> = initial_manager
        .get_property("Domains")
        .await
        .map_err(|e| untouched(e.to_string()))?;
    if conflicts(link.index, domain, &routes) {
        return Err(untouched("another owner covers this mesh DNS zone".into()));
    }
    let context = Context {
        link,
        connection: connection.clone(),
        owner: owner.clone(),
        expected: initial.clone(),
        initial,
        reverted: false,
        restore_step: 0,
    };
    check(&context, true)
        .await
        .map_err(|e| untouched(e.reason))?;
    Ok(context)
}
async fn configure(mut context: Context, endpoint: SocketAddrV4, domain: String) -> Completion {
    let result = async {
        check(&context, true).await?;
        let own = link_proxy(&context)
            .await
            .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?;
        if values(&own)
            .await
            .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?
            != context.expected
        {
            return Err(failure(
                "mesh DNS preflight changed before first write",
                DnsState::CleanupRequired,
            ));
        }
        let context = &mut context;
        let desired = Values::desired(endpoint, &domain);
        macro_rules! write {
            ($method:literal,$field:ident) => {{
                let manager = manager(context)
                    .await
                    .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?;
                let (): () = manager
                    .call($method, &(context.link.index, desired.$field.clone()))
                    .await
                    .map_err(write_failure)?;
                context.expected.$field = desired.$field.clone();
                check(context, true).await?;
            }};
        }
        write!("SetLinkDefaultRoute", default_route);
        write!("SetLinkDNSOverTLS", tls);
        write!("SetLinkDNSSEC", dnssec);
        write!("SetLinkDNSEx", dns);
        write!("SetLinkDomains", domains);
        let own = link_proxy(context)
            .await
            .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?;
        if values(&own)
            .await
            .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?
            != desired
        {
            return Err(failure(
                "mesh DNS readback differs",
                DnsState::CleanupRequired,
            ));
        }
        let manager = manager(context)
            .await
            .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?;
        let domains: Vec<(i32, String, bool)> = manager
            .get_property("Domains")
            .await
            .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?;
        if conflicts(context.link.index, &domain, &domains) {
            return Err(failure(
                "mesh DNS domain changed during publication",
                DnsState::CleanupRequired,
            ));
        }
        check(context, true).await
    }
    .await;
    Completion {
        context: Some(context),
        result,
    }
}
async fn revert(mut context: Context) -> Completion {
    let result = async {
        check(&context, false).await?;
        let own = link_proxy(&context)
            .await
            .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?;
        if !context.reverted {
            if values(&own)
                .await
                .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?
                != context.expected
            {
                return Err(failure(
                    "mesh DNS settings changed; preserve foreign owner",
                    DnsState::CleanupRequired,
                ));
            }
            // Restore exactly the original captured tuple, not RevertLink's defaults.
            macro_rules! restore {
                ($step:literal,$method:literal,$field:ident) => {{
                    if context.restore_step == $step {
                        let manager = manager(&context)
                            .await
                            .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?;
                        let (): () = manager
                            .call(
                                $method,
                                &(context.link.index, context.initial.$field.clone()),
                            )
                            .await
                            .map_err(write_failure)?;
                        context.expected.$field = context.initial.$field.clone();
                        context.restore_step += 1;
                        check(&context, false).await?;
                    }
                }};
            }
            restore!(0, "SetLinkDomains", domains);
            restore!(1, "SetLinkDNSEx", dns);
            restore!(2, "SetLinkDNSOverTLS", tls);
            restore!(3, "SetLinkDNSSEC", dnssec);
            restore!(4, "SetLinkDefaultRoute", default_route);
            context.reverted = true;
        }
        // An acknowledged revert is never repeated after a failed observation.
        let observed = values(&own)
            .await
            .map_err(|e| failure(e.to_string(), DnsState::CleanupRequired))?;
        if observed != context.initial {
            return Err(failure(
                "mesh DNS revert differs from original link state",
                DnsState::CleanupRequired,
            ));
        }
        check(&context, false).await
    }
    .await;
    Completion {
        context: Some(context),
        result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cancelled_wait_retains_original_operation_and_delayed_failure() {
        let (release, held) = tokio::sync::oneshot::channel();
        let mut task = Some(tokio::spawn(async move {
            held.await.unwrap();
            Completion {
                context: None,
                result: Err(failure(
                    "owned partial-write failure",
                    DnsState::CleanupRequired,
                )),
            }
        }));
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(1),
                join_original(&mut task)
            )
            .await
            .is_err()
        );
        assert!(task.is_some());
        release.send(()).unwrap();
        let done = join_original(&mut task).await.unwrap().unwrap();
        assert!(task.is_none());
        let error = done.result.unwrap_err();
        assert_eq!(error.state, DnsState::CleanupRequired);
        assert_eq!(error.reason, "owned partial-write failure");
        assert!(join_original(&mut task).await.is_none());
    }
    #[test]
    fn mesh_zone_refuses_foreign_parent_equal_child_even_without_dns_servers() {
        let own = zone(&[1; 32]);
        for name in [
            own.clone(),
            format!("x.{own}"),
            "centeral.internal".into(),
            "internal".into(),
        ] {
            assert!(conflicts(7, &own, &[(8, name, true)]));
        }
        assert!(!conflicts(
            7,
            &own,
            &[
                (8, ".".into(), true),
                (9, zone(&[2; 32]), true),
                (7, own.clone(), true)
            ]
        ));
    }
    #[test]
    fn mesh_settings_keep_port_and_never_default_or_root_dns() {
        let own = zone(&[1; 32]);
        let v = Values::desired(
            SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 49123),
            &own,
        );
        assert_eq!(v.dns, vec![(2, vec![127, 0, 0, 1], 49123, String::new())]);
        assert_eq!(v.domains, vec![(own, true)]);
        assert!(!v.default_route);
        assert_eq!((v.tls.as_str(), v.dnssec.as_str()), ("no", "no"));
    }
}
