//! Windows Provider operations use the original authenticated endpoint and lease.
use serde::{Deserialize, Serialize};

use super::{
    HandoffTicket, LeaseBinding, PrepareUnderlay, RetireUnderlayOperationsThrough, UnderlayQuery,
    UnderlayRetirementQuery, UnderlayStatus,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsProcessStamp {
    pub pid: u32,
    pub creation_filetime: u64,
    pub user_sid: Vec<u8>,
}

impl WindowsProcessStamp {
    /// Validates the wire shape. The native process pin independently observes identity.
    pub fn is_well_formed(&self) -> bool {
        self.pid != 0
            && self.creation_filetime != 0
            && self.user_sid.first() == Some(&1)
            && self.user_sid.get(1).is_some_and(|count| {
                *count <= 15 && self.user_sid.len() == 8 + 4 * usize::from(*count)
            })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsPipeName {
    pub nonce: [u8; 32],
}

impl std::fmt::Debug for WindowsPipeName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("WindowsPipeName([REDACTED])")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsUnderlayProviderIdentity {
    pub provider_instance_id: String,
    pub provider_generation: u64,
    pub account_id: String,
    pub process: WindowsProcessStamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsPreparedUnderlay {
    pub binding: LeaseBinding,
    pub ticket: HandoffTicket,
    pub attach_timeout_secs: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsBindUnderlayHelper {
    pub binding: LeaseBinding,
    /// Observed by the GUI from the original consent-launched child it retains.
    pub child: WindowsProcessStamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsBoundUnderlayHelper {
    pub child: WindowsProcessStamp,
    pub pipe: WindowsPipeName,
    pub status: UnderlayStatus,
}

/// An authenticated blocker for the exact Windows activation reviewed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowsActivationUnavailableReason {
    DnsPolicyUnavailable,
    CleanupNeeded,
}

/// Read-only preflight. CanAttempt carries no route or DNS readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsActivationReview {
    CanAttempt,
    Unavailable(WindowsActivationUnavailableReason),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WindowsUnderlayRequest {
    Identity,
    ReviewActivation {
        intent: PrepareUnderlay,
    },
    Prepare {
        intent: PrepareUnderlay,
    },
    Bind {
        helper: WindowsBindUnderlayHelper,
    },
    Get {
        query: UnderlayQuery,
    },
    Stop {
        binding: LeaseBinding,
    },
    Retire {
        retirement: RetireUnderlayOperationsThrough,
    },
    RetiredThrough {
        query: UnderlayRetirementQuery,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum WindowsUnderlayResponse {
    Identity(WindowsUnderlayProviderIdentity),
    ActivationCanAttempt {
        owner_app_id: String,
        intent: PrepareUnderlay,
    },
    ActivationUnavailable {
        owner_app_id: String,
        intent: PrepareUnderlay,
        reason: WindowsActivationUnavailableReason,
    },
    Prepared(WindowsPreparedUnderlay),
    Bound(WindowsBoundUnderlayHelper),
    Status {
        owner_app_id: String,
        query: UnderlayQuery,
        status: Option<UnderlayStatus>,
    },
    Stopped(UnderlayStatus),
    Retired {
        owner_app_id: String,
        retirement: RetireUnderlayOperationsThrough,
    },
    RetiredThrough {
        owner_app_id: String,
        query: UnderlayRetirementQuery,
        through: u64,
    },
}
