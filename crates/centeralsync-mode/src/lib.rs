//! Saved sync direction shared by the store, planner and read-only catalog.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    #[default]
    SendReceive,
    SendOnly,
    ReceiveOnly,
}

impl SyncMode {
    pub const fn publishes(self) -> bool {
        matches!(self, Self::SendReceive | Self::SendOnly)
    }

    pub const fn receives(self) -> bool {
        matches!(self, Self::SendReceive | Self::ReceiveOnly)
    }
}

impl fmt::Display for SyncMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::SendReceive => "Send and receive",
            Self::SendOnly => "Send only",
            Self::ReceiveOnly => "Receive only",
        })
    }
}
