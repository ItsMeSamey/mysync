//! Validation shared by both sides of the original adapter attachment.
use centeral_sdk::{underlay::LeaseBinding, vpn::ClientConfiguration};
use std::{io, net::IpAddr};

pub fn validate_address_configuration(
    binding: &LeaseBinding,
    configuration: &ClientConfiguration,
    original_expiry: u64,
    now: u64,
) -> io::Result<()> {
    if !binding.is_valid()
        || configuration.digest().ok().as_deref() != Some(binding.config_digest.as_str())
        || configuration.expires_at_unix_seconds != original_expiry
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "original negotiated address configuration mismatch",
        ));
    }
    if original_expiry
        .checked_sub(now)
        .is_none_or(|remaining| remaining == 0 || remaining > 3600)
    {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

pub fn address_setup_collides(
    configuration: &ClientConfiguration,
    local: IpAddr,
    remote: IpAddr,
    bootstrap_dns: Option<IpAddr>,
) -> bool {
    [Some(local), Some(remote), bootstrap_dns]
        .into_iter()
        .flatten()
        .any(|endpoint| {
            let canonical = endpoint.to_canonical();
            canonical == IpAddr::V4(configuration.network.ipv4)
                || configuration
                    .network
                    .ipv6
                    .is_some_and(|ipv6| canonical == IpAddr::V6(ipv6).to_canonical())
        })
}

#[cfg(any(windows, test))]
pub(crate) enum AddressPrompt<T> {
    Approved(T),
    Declined,
    Failed,
    FinishCleanup,
}

#[cfg(any(windows, test))]
pub(crate) fn classify_address_prompt<T>(
    result: io::Result<Option<T>>,
    still_current: bool,
) -> AddressPrompt<T> {
    if !still_current {
        return AddressPrompt::FinishCleanup;
    }
    match result {
        Ok(Some(consent)) => AddressPrompt::Approved(consent),
        Ok(None) => AddressPrompt::Declined,
        Err(_) => AddressPrompt::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::{
        protocol::SessionOperationId,
        vpn::{ClientDnsPolicy, ExitDestinationPolicy, ExitNetwork},
    };

    fn fixture() -> (LeaseBinding, ClientConfiguration) {
        let configuration = ClientConfiguration {
            network: ExitNetwork {
                mtu: 1280,
                ipv4: "10.44.0.2".parse().unwrap(),
                ipv6: Some("fd00::2".parse().unwrap()),
                dns: vec!["1.1.1.1".parse().unwrap()],
                dns_service: None,
            },
            access: ExitDestinationPolicy::InternetOnly,
            expires_at_unix_seconds: 1200,
            dns_policy: ClientDnsPolicy::ExitOnly,
        };
        let binding = LeaseBinding {
            provider_instance_id: "provider".into(),
            provider_generation: 3,
            account_id: "account".into(),
            session_id: "session".into(),
            owner_app_id: "owner".into(),
            peer_account_id: "peer".into(),
            peer_id: "device".into(),
            operation_id: SessionOperationId {
                namespace: "0123456789abcdef0123456789abcdef".into(),
                sequence: 1,
            },
            lease_id: "lease".into(),
            underlay_epoch: 1,
            config_digest: configuration.digest().unwrap(),
        };
        (binding, configuration)
    }

    #[test]
    fn negotiated_address_configuration_rejects_replacement_and_exact_expiry() {
        let (binding, configuration) = fixture();
        assert!(validate_address_configuration(&binding, &configuration, 1200, 1000).is_ok());
        assert_eq!(
            validate_address_configuration(&binding, &configuration, 1200, 1200)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(validate_address_configuration(&binding, &configuration, 1201, 1000).is_err());
        let mut replaced = configuration.clone();
        replaced.network.ipv4 = "10.44.0.3".parse().unwrap();
        assert!(validate_address_configuration(&binding, &replaced, 1200, 1000).is_err());
        replaced.network.ipv4 = configuration.network.ipv4;
        replaced.network.dns = vec!["9.9.9.9".parse().unwrap()];
        assert!(validate_address_configuration(&binding, &replaced, 1200, 1000).is_err());
    }

    #[test]
    fn address_setup_rejects_exact_original_transport_or_bootstrap_collision() {
        let (_, configuration) = fixture();
        let local = "192.0.2.2".parse().unwrap();
        let remote = "198.51.100.1".parse().unwrap();
        assert!(!address_setup_collides(&configuration, local, remote, None));
        assert!(address_setup_collides(
            &configuration,
            "10.44.0.2".parse().unwrap(),
            remote,
            None
        ));
        assert!(address_setup_collides(
            &configuration,
            local,
            "fd00::2".parse().unwrap(),
            None
        ));
        assert!(address_setup_collides(
            &configuration,
            local,
            remote,
            Some("::ffff:10.44.0.2".parse().unwrap())
        ));
    }
    #[test]
    fn expiry_while_local_address_dialog_is_open_selects_original_cleanup() {
        use super::AddressPrompt::*;
        assert!(matches!(
            classify_address_prompt(Ok(Some(())), false),
            FinishCleanup
        ));
        assert!(matches!(
            classify_address_prompt::<()>(Err(io::ErrorKind::Interrupted.into()), false),
            FinishCleanup
        ));
        assert!(matches!(
            classify_address_prompt::<()>(Err(io::ErrorKind::Other.into()), true),
            Failed
        ));
        assert!(matches!(
            classify_address_prompt::<()>(Ok(None), true),
            Declined
        ));
        match classify_address_prompt(Ok(Some(())), true) {
            Approved(()) => {}
            _ => panic!("current affirmative dialog did not approve"),
        }
    }
}
