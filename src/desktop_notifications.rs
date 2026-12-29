// SPDX-License-Identifier: MIT
//! The two Linux notification producers share the system session D-Bus path.
use centeral_sdk::protocol::NotificationUrgency;
use dbus::{
    Message,
    arg::{PropMap, RefArg, Variant, messageitem::MessageItem},
    ffidisp::{BusType, Connection},
};

const SERVICE: &str = "org.freedesktop.Notifications";
const OBJECT: &str = "/org/freedesktop/Notifications";

// The original zbus connection used no method timeout. libdbus defines
// DBUS_TIMEOUT_INFINITE as INT_MAX. This is separate from the toast lifetime.
const REPLY_TIMEOUT: i32 = i32::MAX;

pub fn show(
    app: &str,
    icon: &str,
    title: &str,
    body: &str,
    urgency: Option<NotificationUrgency>,
    expiration_ms: i32,
) -> bool {
    // D-Bus strings cannot contain NUL. Invalid input isn't delivered.
    if [app, icon, title, body]
        .iter()
        .any(|value| value.contains('\0'))
    {
        return false;
    }
    let Ok(connection) = Connection::get_private(BusType::Session) else {
        return false;
    };
    let Ok(mut message) = Message::new_method_call(SERVICE, OBJECT, SERVICE, "Notify") else {
        return false;
    };
    let mut hints = PropMap::new();
    if let Some(urgency) = urgency {
        let value = match urgency {
            NotificationUrgency::Low => 0u8,
            NotificationUrgency::Normal => 1u8,
            NotificationUrgency::Critical => 2u8,
        };
        hints.insert(
            "urgency".to_owned(),
            Variant(Box::new(value) as Box<dyn RefArg>),
        );
    }
    message.append_all((
        app,
        0u32,
        icon,
        title,
        body,
        Vec::<String>::new(),
        hints,
        expiration_ms,
    ));
    let Ok(reply) = connection.send_with_reply_and_block(message, REPLY_TIMEOUT) else {
        return false;
    };
    matches!(reply.get_items().as_slice(), [MessageItem::UInt32(_)])
}

#[cfg(test)]
mod tests {
    use super::*;

    // Invoked only by the private-session fake service runner. Never uses an
    // ordinary user's bus or an actual notification daemon.
    #[test]
    #[ignore = "requires tests/private_linux_notification_bus.c"]
    fn private_session_notify_contract() {
        assert_eq!(
            std::env::var("MYSYNC_PRIVATE_NOTIFICATION_TEST").as_deref(),
            Ok("1")
        );
        for (name, urgency) in [
            ("low", NotificationUrgency::Low),
            ("normal", NotificationUrgency::Normal),
            ("critical", NotificationUrgency::Critical),
        ] {
            assert!(show(
                "mysync.fixture",
                "",
                name,
                "Unicode café",
                Some(urgency),
                -1
            ));
        }
        assert!(show(
            "Centeral",
            "centeral",
            "Centeral",
            "A linked device requested a sync.",
            None,
            5000
        ));
        // A delayed genuine reply must not be lost to an arbitrary 2s timeout.
        assert!(show(
            "mysync.fixture",
            "",
            "delayed",
            "Unicode café",
            None,
            -1
        ));
        assert!(!show(
            "mysync.fixture",
            "",
            "denied",
            "Unicode café",
            None,
            -1
        ));
        assert!(!show(
            "mysync.fixture",
            "",
            "invalid\0string",
            "never sent",
            None,
            -1
        ));
    }
}
