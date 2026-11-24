//! Shared checks for the original Provider VPN session.
use super::ServiceState;
use centeral_sdk::{
    protocol::{SessionStatus, SessionTransport},
    vpn::PROTOCOL,
};

pub(super) type Outcome<T> = Result<T, &'static str>;

pub(super) fn validate_local_group_membership(
    state: &ServiceState,
    target: &centeral_sdk::protocol::Target,
) -> Outcome<()> {
    if let centeral_sdk::protocol::Target::Group { group_id } = target {
        let group = state
            .groups
            .iter()
            .find(|group| &group.id == group_id)
            .ok_or("VPN group no longer exists")?;
        if !matches!(
            super::unique_group_member_index(group, &state.local_public_key),
            Ok(Some(_))
        ) {
            return Err("VPN local group membership is missing or ambiguous");
        }
    }
    Ok(())
}

pub(super) fn validate_terminal_session(
    state: &ServiceState,
    app: &str,
    session_id: &str,
) -> Outcome<()> {
    let session = state
        .sessions
        .iter()
        .find(|session| session.id == session_id && session.owner_app == app)
        .ok_or("original VPN session terminal record missing")?;
    if session.protocol != PROTOCOL
        || session.transport != SessionTransport::Datagram
        || !matches!(
            session.status,
            SessionStatus::Closed | SessionStatus::Rejected
        )
        || state.session_routes.get(session_id).is_none_or(|routes| {
            routes.iter().any(|route| {
                !matches!(
                    route.status,
                    SessionStatus::Closed | SessionStatus::Rejected
                )
            })
        })
    {
        return Err("original VPN session is not terminal");
    }
    Ok(())
}
