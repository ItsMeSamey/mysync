//! Read the actual configured bootstrap and the exact physical adapter settings.
use super::ServiceRuntime;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsDesktopBootstrap {
    pub resolvers: Vec<Ipv4Addr>,
    pub questions: Vec<(String, bool)>,
    pub sample: Ipv4Addr,
}

impl ServiceRuntime {
    /// Review the configured bootstrap names and the DNS choices on the
    /// current physical adapter of this exact connected device generation.
    /// This observation makes no network writes and grants no activation authority.
    pub async fn windows_desktop_bootstrap(
        &self,
        account: &str,
        device: &str,
        generation: u64,
    ) -> Result<WindowsDesktopBootstrap, String> {
        let service = self
            .tasks
            .managed_service
            .as_ref()
            .ok_or("Connection service unavailable")?;
        if service.state.lock().await.local_public_key != account {
            return Err("The connection service account changed".into());
        }
        let network = service
            .network
            .as_ref()
            .ok_or("Connection service unavailable")?
            .clone();
        let device: [u8; 32] = hex::decode(device)
            .map_err(|_| "Invalid exit device")?
            .try_into()
            .map_err(|_| "Invalid exit device")?;
        let current = self.retirement.clone();
        tokio::task::spawn_blocking(move || {
            if current.status() != super::runtime_retirement::RetirementStatus::Active {
                return Err("Connection service changed".into());
            }
            let original = network
                .observe_original_route(device, generation)
                .ok_or("A direct physical connection to this exit is required")?;
            let fact = original.current().ok_or("The original exit path changed")?;
            let path = libudx_windows_unicast::Path::lookup(fact.local_addr, fact.remote_addr)
                .map_err(|_| "The original physical adapter could not be verified")?;
            let resolvers = path
                .configured_ipv4_dns()
                .map_err(|_| "The physical adapter DNS settings could not be read")?
                .into_iter()
                .filter(|address| {
                    let destination = SocketAddr::new(IpAddr::V4(*address), 53);
                    let wildcard = SocketAddr::from(([0, 0, 0, 0], 0));
                    libudx_windows_unicast::Path::lookup(wildcard, destination)
                        .is_ok_and(|other| path.same_adapter(other))
                })
                .collect::<Vec<_>>();
            let bootstrap = review_nodes(
                network.windows_bootstrap_nodes(),
                &resolvers,
                [fact.local_addr.ip(), fact.remote_addr.ip()],
            )?;
            if original.current().is_none()
                || current.status() != super::runtime_retirement::RetirementStatus::Active
            {
                return Err("The original exit path changed".into());
            }
            Ok(bootstrap)
        })
        .await
        .map_err(|_| "The physical adapter settings could not be read".to_owned())?
    }
}

fn review_nodes(
    nodes: &[String],
    resolvers: &[Ipv4Addr],
    endpoints: [IpAddr; 2],
) -> Result<WindowsDesktopBootstrap, String> {
    if resolvers.is_empty() {
        return Err("The original physical adapter has no IPv4 DNS server available".into());
    }
    let mut questions = Vec::new();
    let mut sample = None;
    for node in nodes {
        let (suggested, host) = node
            .split_once('@')
            .map_or((None, node.as_str()), |(ip, host)| {
                (ip.parse::<Ipv4Addr>().ok(), host)
            });
        let Some((name, port)) = host.rsplit_once(':') else {
            continue;
        };
        if port.parse::<u16>().ok().filter(|port| *port != 0).is_none() {
            continue;
        }
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        if name.is_empty()
            || name.parse::<IpAddr>().is_ok()
            || !name.contains('.')
            || !name.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        {
            continue;
        }
        if !questions.iter().any(|(prior, _)| prior == &name) {
            questions.push((name, false));
        }
        if sample.is_none() {
            sample = suggested.filter(|ip| {
                !resolvers.contains(ip)
                    && !endpoints.contains(&IpAddr::V4(*ip))
                    && !ip.is_private()
                    && !ip.is_link_local()
                    && !ip.is_loopback()
                    && !ip.is_multicast()
                    && !ip.is_unspecified()
                    && !ip.is_broadcast()
            });
        }
    }
    let sample = sample
        .ok_or("No independent IPv4 route check is available from the configured bootstrap")?;
    if questions.is_empty() {
        return Err("The connection service has no configured bootstrap names".into());
    }
    Ok(WindowsDesktopBootstrap {
        resolvers: resolvers.to_vec(),
        questions,
        sample,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reviews_only_configured_bootstrap_names_and_keeps_original_endpoints_out_of_sample() {
        let nodes = vec![
            "8.8.8.8@first.example:5000".into(),
            "8.8.4.4@second.example:5000".into(),
        ];
        let resolver = Ipv4Addr::new(192, 168, 0, 1);
        let types = review_nodes(
            &nodes,
            &[resolver],
            ["8.8.8.8".parse().unwrap(), "192.168.0.9".parse().unwrap()],
        )
        .unwrap();
        assert_eq!(types.resolvers, [resolver]);
        assert_eq!(types.sample, Ipv4Addr::new(8, 8, 4, 4));
        assert_eq!(
            types.questions,
            [
                ("first.example".into(), false),
                ("second.example".into(), false)
            ]
        );
        assert!(
            review_nodes(
                &nodes,
                &[],
                ["8.8.8.8".parse().unwrap(), "192.168.0.9".parse().unwrap()]
            )
            .is_err()
        );
    }
}
