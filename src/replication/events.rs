//! events related to replication
use crate::{HypercoreError, common::BitfieldUpdate};
use async_broadcast::{InactiveReceiver, Receiver, Sender, broadcast};

// Requests must never be silently discarded. Hypercore JS retains live requests in
// its replicator until they complete or are cancelled. A small overflowing broadcast
// queue can otherwise strand `get`/`seek`/`update` callers forever. Keep a reasonably
// sized notification buffer and use awaited broadcast for request events below so
// backpressure is explicit instead of lossy.
static MAX_EVENT_QUEUE_CAPACITY: usize = 1024;

/// Event emitted by [`crate::Hypercore::event_subscribe`]
#[derive(Debug, Clone)]
/// Emitted when [`crate::Hypercore::get`] is called when the block is missing.
pub struct Get {
    /// Index of the requested block
    pub index: u64,
    /// When the block is gotten this emits an event
    pub get_result: Sender<()>,
}

/// Emitted when a sparse byte seek needs a remote proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seek {
    /// Logical byte offset requested by the session.
    pub bytes: u64,
    /// Per-block encryption padding to include in the wire seek request.
    pub padding: u64,
    /// First block in the unresolved Merkle seek span.
    pub start: u64,
    /// Exclusive end block in the unresolved span. Zero with `start >= length`
    /// denotes an out-of-bounds seek that requires a tree upgrade.
    pub end: u64,
}

/// Emitted when a session needs a newer authenticated head or manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Upgrade {}

/// Emitted when
#[derive(Debug, Clone)]
pub struct DataUpgrade {}

/// Emitted when core gets new blocks
#[derive(Debug, Clone)]
pub struct Have {
    /// Starting index of the blocks we have
    pub start: u64,
    /// The number of blocks
    pub length: u64,
    /// True when this range was cleared locally rather than downloaded.
    pub drop: bool,
}

/// Authenticated group head advertised after a tree-head change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupHead {
    /// Hypercore key whose head changed.
    pub key: [u8; 32],
    /// New authenticated length.
    pub length: u64,
    /// New authenticated fork.
    pub fork: u64,
}

/// Group membership head update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupUpdate {
    /// Registered group key.
    pub group: [u8; 32],
    /// Updated member head.
    pub head: GroupHead,
}

impl From<&BitfieldUpdate> for Have {
    fn from(
        BitfieldUpdate {
            start,
            length,
            drop,
        }: &BitfieldUpdate,
    ) -> Self {
        Have {
            start: *start,
            length: *length,
            drop: *drop,
        }
    }
}

#[derive(Debug, Clone)]
/// Core events relevant to replication
pub enum Event {
    /// Emmited when core.get(i) happens for a missing block
    Get(Get),
    /// Emitted when a session byte seek requires remote Merkle data.
    Seek(Seek),
    /// Emitted when a session requests a remote authenticated-head upgrade.
    Upgrade(Upgrade),
    /// Emmitted when data.upgrade applied
    DataUpgrade(DataUpgrade),
    /// Emmitted when core gets new blocks
    Have(Have),
    /// Emitted when a grouped core changes authenticated head.
    GroupUpdate(GroupUpdate),
}

/// Stable identity of a high-level remote request.
///
/// Unlike the broadcast [`Event`] value this contains no per-listener channel
/// state. The high-level Replicator uses these keys to keep request ownership
/// alive while peers connect, disconnect and retry work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum PendingRequest {
    Get(u64),
    Seek {
        id: u64,
        bytes: u64,
        padding: u64,
        start: u64,
        end: u64,
    },
    Upgrade,
}

impl PendingRequest {
    pub(crate) fn event(self) -> Event {
        match self {
            Self::Get(index) => get_request_event(index),
            Self::Seek {
                bytes,
                padding,
                start,
                end,
                ..
            } => Seek {
                bytes,
                padding,
                start,
                end,
            }
            .into(),
            Self::Upgrade => Upgrade {}.into(),
        }
    }
}

/// Receiver for replication events.
#[derive(Debug)]
pub struct EventReceiver {
    live: Receiver<Event>,
}

impl EventReceiver {
    /// Receive the next live replication event.
    pub async fn recv(&mut self) -> Result<Event, async_broadcast::RecvError> {
        self.live.recv().await
    }

    /// Return whether no live event is immediately queued.
    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }
}

fn get_request_event(index: u64) -> Event {
    let (mut tx, _rx) = broadcast(1);
    tx.set_await_active(false);
    Get {
        index,
        get_result: tx,
    }
    .into()
}

/// Derive From<msg> for Enum where enum variant and msg have the same name
macro_rules! impl_from_for_enum_variant {
    ($enum_name:ident, $variant_and_msg_name:ident) => {
        impl From<$variant_and_msg_name> for $enum_name {
            fn from(value: $variant_and_msg_name) -> Self {
                $enum_name::$variant_and_msg_name(value)
            }
        }
    };
}

impl_from_for_enum_variant!(Event, Get);
impl_from_for_enum_variant!(Event, Seek);
impl_from_for_enum_variant!(Event, Upgrade);
impl_from_for_enum_variant!(Event, DataUpgrade);
impl_from_for_enum_variant!(Event, Have);
impl_from_for_enum_variant!(Event, GroupUpdate);

#[derive(Debug)]
pub(crate) struct Events {
    /// Channel for core events
    pub(crate) channel: Sender<Event>,
    /// Kept around so `Events::channel` stays open.
    _receiver: InactiveReceiver<Event>,
}

impl Events {
    pub(crate) fn new() -> Self {
        let (mut channel, receiver) = broadcast(MAX_EVENT_QUEUE_CAPACITY);
        channel.set_await_active(false);
        let _receiver = receiver.deactivate();
        Self { channel, _receiver }
    }

    pub(crate) fn subscribe(&self) -> EventReceiver {
        EventReceiver {
            live: self.channel.new_receiver(),
        }
    }

    /// Broadcast a replication event. Delivery is best effort when no replicator is subscribed.
    pub(crate) fn send<T: Into<Event>>(&self, evt: T) -> Result<(), HypercoreError> {
        let evt = evt.into();
        let _errs_when_no_replicators_subscribed = self.channel.try_broadcast(evt);
        Ok(())
    }

    /// Best-effort notification for a low-level missing read. This deliberately
    /// does not retain scheduler ownership: low-level callers do not hold a
    /// request lease, so keeping one here would leak remote work indefinitely.
    pub(crate) fn send_on_get(&self, index: u64) -> Receiver<()> {
        let (mut tx, rx) = broadcast(1);
        tx.set_await_active(false);
        let _ = self.channel.try_broadcast(
            Get {
                index,
                get_result: tx,
            }
            .into(),
        );
        rx
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::replication::CoreMethodsError;

    #[async_std::test]
    async fn test_events() -> Result<(), CoreMethodsError> {
        let mut core = crate::core::tests::create_hypercore_with_data(0).await?;

        // Check that appending data emits a DataUpgrade and Have event

        let mut rx = core.event_subscribe();
        let handle = async_std::task::spawn(async move {
            let mut out = vec![];
            loop {
                if out.len() == 2 {
                    return (out, rx);
                }
                if let Ok(evt) = rx.recv().await {
                    out.push(evt);
                }
            }
        });
        core.append(b"foo").await?;
        let (res, mut rx) = handle.await;
        assert!(matches!(res[0], Event::DataUpgrade(_)));
        assert!(matches!(
            res[1],
            Event::Have(Have {
                start: 0,
                length: 1,
                drop: false
            })
        ));
        // no messages in queue
        assert!(rx.is_empty());

        // Check that Hypercore::get for missing data emits a Get event

        let handle = async_std::task::spawn(async move {
            let mut out = vec![];
            loop {
                if out.len() == 1 {
                    return (out, rx);
                }
                if let Ok(evt) = rx.recv().await {
                    out.push(evt);
                }
            }
        });
        assert_eq!(core.get(1).await?, None);
        let (res, rx) = handle.await;
        assert!(matches!(
            res[0],
            Event::Get(Get {
                index: 1,
                get_result: _
            })
        ));
        // no messages in queue
        assert!(rx.is_empty());
        Ok(())
    }

    #[test]
    fn late_subscribers_do_not_replay_request_state() {
        let events = Events::new();
        let _ = events.send_on_get(7);
        let first = events.subscribe();
        let second = events.subscribe();
        assert!(first.is_empty());
        assert!(second.is_empty());
    }
}
