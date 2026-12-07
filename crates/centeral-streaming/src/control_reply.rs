#![forbid(unsafe_code)]

use crate::backend::InputReleaseReport;
use crate::input::MAX_INPUT_BYTES;
use serde::{Deserialize, Serialize};

/// Replies travel on the existing authenticated, ordered control channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlReply {
    InputReleased {
        sequence: u64,
        report: InputReleaseReport,
    },
    /// Last processed input sequence orders pauses against an explicit Resume.
    ControlState {
        sequence: u64,
        permitted: bool,
        active: bool,
    },
    /// Terminal input release after the host has stopped applying remote input.
    HostStopping {
        stop_id: u64,
        sequence: u64,
        report: InputReleaseReport,
    },
    /// Sent only after the host has consumed the viewer's exact stop receipt.
    HostStopConfirmed { stop_id: u64, sequence: u64 },
}

/// This terminal receipt does not consume an InputQueue sequence number.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlAck {
    HostStopped { stop_id: u64, sequence: u64 },
}

pub fn encode_reply(reply: &ControlReply) -> Result<Vec<u8>, String> {
    let bounded = match reply {
        ControlReply::ControlState {
            sequence,
            permitted,
            active,
        } => {
            if *active && (!*permitted || *sequence == 0) {
                return Err("Invalid remote control state".into());
            }
            reply.clone()
        }
        ControlReply::InputReleased { sequence, report } => {
            if *sequence == 0 {
                return Err("Invalid input release acknowledgement".into());
            }
            ControlReply::InputReleased {
                sequence: *sequence,
                report: bounded_report(report),
            }
        }
        ControlReply::HostStopping {
            stop_id,
            sequence,
            report,
        } => {
            if *stop_id == 0 {
                return Err("Invalid host stop receipt".into());
            }
            ControlReply::HostStopping {
                stop_id: *stop_id,
                sequence: *sequence,
                report: bounded_report(report),
            }
        }
        ControlReply::HostStopConfirmed { stop_id, .. } => {
            if *stop_id == 0 {
                return Err("Invalid host stop confirmation".into());
            }
            reply.clone()
        }
    };
    let bytes = serde_json::to_vec(&bounded)
        .map_err(|_| "Could not encode input release acknowledgement")?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err("Input release acknowledgement exceeds its limit".into());
    }
    Ok(bytes)
}

fn bounded_report(report: &InputReleaseReport) -> InputReleaseReport {
    let mut bounded = report.clone();
    bounded.errors = report
        .errors
        .iter()
        .take(3)
        .map(|error| {
            let mut text = String::new();
            for ch in error.chars() {
                let ch = if ch.is_control() { ' ' } else { ch };
                if text.len() + ch.len_utf8() > 120 {
                    break;
                }
                text.push(ch);
            }
            text
        })
        .collect();
    if report.errors.len() > 3 {
        bounded
            .errors
            .push("Additional errors retained on host".into());
    }
    bounded
}

pub fn decode_reply(bytes: &[u8]) -> Result<ControlReply, String> {
    if bytes.is_empty() || bytes.len() > MAX_INPUT_BYTES {
        return Err("Invalid input release acknowledgement size".into());
    }
    let reply: ControlReply =
        serde_json::from_slice(bytes).map_err(|_| "Invalid input release acknowledgement")?;
    match &reply {
        ControlReply::InputReleased { sequence, report }
            if *sequence > 0
                && report.errors.len() <= 4
                && report.errors.iter().all(|e| e.len() <= 120) =>
        {
            Ok(reply)
        }
        ControlReply::ControlState {
            sequence,
            permitted,
            active,
        } if !*active || (*permitted && *sequence > 0) => Ok(reply),
        ControlReply::HostStopping {
            stop_id, report, ..
        } if *stop_id > 0
            && report.errors.len() <= 4
            && report.errors.iter().all(|error| error.len() <= 120) =>
        {
            Ok(reply)
        }
        ControlReply::HostStopConfirmed { stop_id, .. } if *stop_id > 0 => Ok(reply),
        _ => Err("Invalid input release acknowledgement".into()),
    }
}

pub fn encode_ack(ack: &ControlAck) -> Result<Vec<u8>, String> {
    let ControlAck::HostStopped { stop_id, .. } = ack;
    if *stop_id == 0 {
        return Err("Invalid host stop acknowledgement".into());
    }
    let bytes =
        serde_json::to_vec(ack).map_err(|_| "Could not encode host stop acknowledgement")?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err("Host stop acknowledgement exceeds its limit".into());
    }
    Ok(bytes)
}

pub fn decode_ack(bytes: &[u8]) -> Result<ControlAck, String> {
    if bytes.is_empty() || bytes.len() > MAX_INPUT_BYTES {
        return Err("Invalid host stop acknowledgement size".into());
    }
    let ack: ControlAck =
        serde_json::from_slice(bytes).map_err(|_| "Invalid host stop acknowledgement")?;
    let ControlAck::HostStopped { stop_id, .. } = &ack;
    if *stop_id == 0 {
        return Err("Invalid host stop acknowledgement".into());
    }
    Ok(ack)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_bounds_diagnostics_without_losing_unreleased_counts() {
        let reply = ControlReply::InputReleased {
            sequence: 19,
            report: InputReleaseReport {
                released_keys: 2,
                released_buttons: 1,
                unreleased_keys: 3,
                unreleased_buttons: 2,
                unreleased_transient: 1,
                errors: vec!["x\n".repeat(2048); 9],
            },
        };
        let bytes = encode_reply(&reply).unwrap();
        assert!(bytes.len() <= MAX_INPUT_BYTES);
        let ControlReply::InputReleased { sequence, report } = decode_reply(&bytes).unwrap() else {
            panic!("Unexpected reply variant")
        };
        assert_eq!(sequence, 19);
        assert_eq!(
            (
                report.unreleased_keys,
                report.unreleased_buttons,
                report.unreleased_transient
            ),
            (3, 2, 1)
        );
        assert_eq!(report.errors.len(), 4);
        assert!(!report.errors[0].contains('\n'));
    }

    #[test]
    fn reply_rejects_zero_sequence_and_oversized_payload() {
        assert!(
            encode_reply(&ControlReply::InputReleased {
                sequence: 0,
                report: InputReleaseReport::default()
            })
            .is_err()
        );
        assert!(decode_reply(&vec![b' '; MAX_INPUT_BYTES + 1]).is_err());
    }
}
