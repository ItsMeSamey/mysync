use super::{Failure, Request, Result};
use centeral_sdk::protocol::SessionRecord;

pub(crate) fn validate_session(
    app: &str,
    original_session: Option<&str>,
    request: &Request,
    session: &SessionRecord,
) -> Result<()> {
    if !request.matches_session(app, session) || original_session.is_some_and(|id| id != session.id)
    {
        return Err(Failure::Protocol);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::{
        protocol::{SessionStatus, SessionTransport, Target},
        vpn::{ExitDestinationPolicy, PROTOCOL},
    };

    #[test]
    fn recovery_observation_checks_saved_session_and_original_device_target() {
        let request = Request {
            own_account: "11".repeat(32),
            owner_epoch: 6,
            exit_account: "22".repeat(32),
            exit_device: "original-device".into(),
            access: ExitDestinationPolicy::InternetOnly,
            system_dns: None,
        };
        let app = "com.smallthingz.centeral.network";
        let mut session = SessionRecord {
            id: "original-session".into(),
            owner_app: app.into(),
            target: request.target(),
            protocol: PROTOCOL.into(),
            transport: SessionTransport::Datagram,
            status: SessionStatus::Closed,
            metadata: Default::default(),
            created_at: 0,
        };
        assert_eq!(validate_session(app, None, &request, &session), Ok(()));
        assert_eq!(
            validate_session(app, Some("original-session"), &request, &session),
            Ok(())
        );
        assert_eq!(
            validate_session(app, Some("later-session"), &request, &session),
            Err(Failure::Protocol)
        );
        session.target = Target::device(request.exit_device.clone());
        assert_eq!(
            validate_session(app, None, &request, &session),
            Err(Failure::Protocol)
        );
        session.target = request.target();
        session.owner_app = "com.smallthingz.centeral.network.qa".into();
        assert_eq!(
            validate_session(app, None, &request, &session),
            Err(Failure::Protocol)
        );
    }
}
