//! Typed linked-device transfer metadata and original-FD commands for the
//! verified Control application, carried inside the common MySync exchange.
//! The account and actual caller lease are bound by the outer service.
//! Neither a source path nor a caller app id appears in these commands.
use crate::file_transfer::TransferOffer;
/// Exactly one marker byte with the original SCM_RIGHTS source descriptor.
pub const SOURCE_FD_MARKER:u8=0x46;
use std::io::{Read, Write};

const MAX_COMMAND_BYTES: usize = 1 + 64 + 64 + 64 + 32 + 2 + 255 + 8 + 64;
const MAX_DEVICES: usize = 256;
const MAX_NAME_BYTES: usize = 256;
const MAX_PLATFORM_BYTES: usize = 128; // existing provider bound
const RECEIPT_BYTES: usize = 32 + 64 + 64 + 8 + 64 + 8 + 1;
const MAX_OBSERVATION_BYTES: usize = 1 + 32 + 1 + 1 + RECEIPT_BYTES;
const MAX_ROSTER_BYTES: usize =
    64 + 2 + MAX_DEVICES * (64 + 2 + MAX_NAME_BYTES + 2 + MAX_PLATFORM_BYTES + 1);

fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn fixed<const N: usize>(input: &mut impl Read) -> Result<String, &'static str> {
    let mut bytes = [0; N];
    input
        .read_exact(&mut bytes)
        .map_err(|_| "Control linked-file field incomplete")?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "Control linked-file identity invalid")?;
    if !hex(text, N) {
        return Err("Control linked-file identity invalid");
    }
    Ok(text.to_owned())
}
fn u16_field(input: &mut impl Read) -> Result<usize, &'static str> {
    let mut raw = [0; 2];
    input
        .read_exact(&mut raw)
        .map_err(|_| "Control linked-file field incomplete")?;
    Ok(u16::from_be_bytes(raw) as usize)
}
fn u64_field(input: &mut impl Read) -> Result<u64, &'static str> {
    let mut raw = [0; 8];
    input
        .read_exact(&mut raw)
        .map_err(|_| "Control linked-file field incomplete")?;
    Ok(u64::from_be_bytes(raw))
}
fn byte(input: &mut impl Read) -> Result<u8, &'static str> {
    let mut raw = [0];
    input
        .read_exact(&mut raw)
        .map_err(|_| "Control linked-file field incomplete")?;
    Ok(raw[0])
}
fn bounded_text(input: &mut impl Read, max: usize) -> Result<String, &'static str> {
    let len = u16_field(input)?;
    if len == 0 || len > max {
        return Err("Control linked-file text exceeds bound");
    }
    let mut bytes = vec![0; len];
    input
        .read_exact(&mut bytes)
        .map_err(|_| "Control linked-file field incomplete")?;
    let text = String::from_utf8(bytes).map_err(|_| "Control linked-file text invalid")?;
    if text.chars().any(char::is_control) {
        return Err("Control linked-file text invalid");
    }
    Ok(text)
}
fn valid_text(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && !text.chars().any(char::is_control)
}
fn append_text(out: &mut Vec<u8>, text: &str) {
    // All fields are checked before constructing a complete command/reply.
    out.extend_from_slice(&(text.len() as u16).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}
fn command_frame(
    input: &mut impl Read,
    decode: impl FnOnce(&mut dyn Read) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let mut len = [0; 4];
    input
        .read_exact(&mut len)
        .map_err(|_| "Control linked-file frame incomplete")?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_COMMAND_BYTES {
        return Err("Control linked-file frame exceeds bound");
    }
    let mut body = (&mut *input).take(len as u64);
    decode(&mut body)?;
    if body.limit() != 0 {
        return Err("Control linked-file trailing fields");
    }
    Ok(())
}
fn write_frame(output: &mut impl Write, body: &[u8]) -> Result<(), &'static str> {
    if body.is_empty() || body.len() > MAX_COMMAND_BYTES {
        return Err("Control linked-file frame exceeds bound");
    }
    output
        .write_all(&(body.len() as u32).to_be_bytes())
        .and_then(|_| output.write_all(body))
        .and_then(|_| output.flush())
        .map_err(|_| "Control linked-file exchange closed")
}

/// Result of an earlier explicit account/peer roster review; this identity
/// conveys no authority on its own. The service rechecks its original owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlFileSelection {
    pub owner: String,
    pub device: String,
}
impl ControlFileSelection {
    fn validate(&self) -> Result<(), &'static str> {
        if hex(&self.owner, 64) && hex(&self.device, 64) {
            Ok(())
        } else {
            Err("Control linked-file selection invalid")
        }
    }
    fn decode(input: &mut impl Read) -> Result<Self, &'static str> {
        Ok(Self {
            owner: fixed::<64>(input)?,
            device: fixed::<64>(input)?,
        })
    }
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.owner.as_bytes());
        out.extend_from_slice(self.device.as_bytes());
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlFileMetadataCommand {
    Roster,
    Review(ControlFileSelection),
    Status {
        selection: ControlFileSelection,
        offer_id: String,
    },
}
impl ControlFileMetadataCommand {
    pub fn read(input: &mut impl Read) -> Result<Self, &'static str> {
        let mut command = None;
        command_frame(input, |mut body| {
            command = Some(match byte(&mut body)? {
                1 => Self::Roster,
                2 => Self::Review(ControlFileSelection::decode(&mut body)?),
                3 => Self::Status {
                    selection: ControlFileSelection::decode(&mut body)?,
                    offer_id: fixed::<32>(&mut body)?,
                },
                _ => return Err("Control linked-file metadata operation unavailable"),
            });
            Ok(())
        })?;
        command.ok_or("Control linked-file metadata operation unavailable")
    }

    pub fn write(&self, output: &mut impl Write) -> Result<(), &'static str> {
        let mut body = Vec::new();
        match self {
            Self::Roster => body.push(1),
            Self::Review(selection) => {
                selection.validate()?;
                body.push(2);
                selection.encode(&mut body);
            }
            Self::Status {
                selection,
                offer_id,
            } => {
                selection.validate()?;
                if !hex(offer_id, 32) {
                    return Err("Control linked-file offer invalid");
                }
                body.push(3);
                selection.encode(&mut body);
                body.extend_from_slice(offer_id.as_bytes());
            }
        }
        write_frame(output, &body)
    }
}

/// One mode-7 command. Start's actual source FD is transferred separately
/// via the authenticated original transport only after this intent parses.
/// There is no path field or replay permission; Cancel addresses only
/// the exact retained original offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlFileAction {
    Start {
        selection: ControlFileSelection,
        review: String,
        offer: TransferOffer,
    },
    Cancel {
        selection: ControlFileSelection,
        offer_id: String,
    },
}
impl ControlFileAction {
    pub fn read(input: &mut impl Read) -> Result<Self, &'static str> {
        let mut command = None;
        command_frame(input, |mut body| {
            command = Some(match byte(&mut body)? {
                1 => {
                    let selection = ControlFileSelection::decode(&mut body)?;
                    let review = fixed::<64>(&mut body)?;
                    let offer = TransferOffer {
                        id: fixed::<32>(&mut body)?,
                        file_name: bounded_text(&mut body, 255)?,
                        size: u64_field(&mut body)?,
                        sha256: fixed::<64>(&mut body)?,
                    };
                    offer
                        .validate()
                        .map_err(|_| "Control linked-file offer invalid")?;
                    Self::Start {
                        selection,
                        review,
                        offer,
                    }
                }
                2 => Self::Cancel {
                    selection: ControlFileSelection::decode(&mut body)?,
                    offer_id: fixed::<32>(&mut body)?,
                },
                _ => return Err("Control linked-file action unavailable"),
            });
            Ok(())
        })?;
        command.ok_or("Control linked-file action unavailable")
    }

    pub fn write(&self, output: &mut impl Write) -> Result<(), &'static str> {
        let mut body = Vec::new();
        match self {
            Self::Start {
                selection,
                review,
                offer,
            } => {
                selection.validate()?;
                if !hex(review, 64) || offer.validate().is_err() {
                    return Err("Control linked-file offer invalid");
                }
                body.push(1);
                selection.encode(&mut body);
                body.extend_from_slice(review.as_bytes());
                body.extend_from_slice(offer.id.as_bytes());
                append_text(&mut body, &offer.file_name);
                body.extend_from_slice(&offer.size.to_be_bytes());
                body.extend_from_slice(offer.sha256.as_bytes());
            }
            Self::Cancel {
                selection,
                offer_id,
            } => {
                selection.validate()?;
                if !hex(offer_id, 32) {
                    return Err("Control linked-file offer invalid");
                }
                body.push(2);
                selection.encode(&mut body);
                body.extend_from_slice(offer_id.as_bytes());
            }
        }
        write_frame(output, &body)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlFileDevice {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub local: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlFileRoster {
    pub owner: String,
    pub devices: Vec<ControlFileDevice>,
}
impl ControlFileRoster {
    fn validate(&self, local: &str) -> Result<(), &'static str> {
        if !hex(local, 64)
            || !hex(&self.owner, 64)
            || self.devices.is_empty()
            || self.devices.len() > MAX_DEVICES
            || !self.devices.windows(2).all(|pair| pair[0].id < pair[1].id)
            || self.devices.iter().any(|row| {
                !hex(&row.id, 64)
                    || !valid_text(&row.name, MAX_NAME_BYTES)
                    || !valid_text(&row.platform, MAX_PLATFORM_BYTES)
                    || row.local != (row.id == local)
            })
            || self.devices.iter().filter(|row| row.local).count() != 1
        {
            return Err("Control linked-file roster invalid");
        }
        Ok(())
    }
    pub fn encode(&self, local: &str) -> Result<Vec<u8>, &'static str> {
        self.validate(local)?;
        let size = 66
            + self
                .devices
                .iter()
                .map(|d| 69 + d.name.len() + d.platform.len())
                .sum::<usize>();
        let mut out = Vec::with_capacity(size);
        out.extend_from_slice(self.owner.as_bytes());
        out.extend_from_slice(&(self.devices.len() as u16).to_be_bytes());
        for row in &self.devices {
            out.extend_from_slice(row.id.as_bytes());
            append_text(&mut out, &row.name);
            append_text(&mut out, &row.platform);
            out.push(u8::from(row.local));
        }
        Ok(out)
    }
    pub fn decode(mut bytes: &[u8], local: &str) -> Result<Self, &'static str> {
        if bytes.len() > MAX_ROSTER_BYTES {
            return Err("Control linked-file roster exceeds bound");
        }
        let owner = fixed::<64>(&mut bytes)?;
        let count = u16_field(&mut bytes)?;
        if count == 0 || count > MAX_DEVICES {
            return Err("Control linked-file roster exceeds bound");
        }
        let mut devices = Vec::with_capacity(count);
        for _ in 0..count {
            let id = fixed::<64>(&mut bytes)?;
            let name = bounded_text(&mut bytes, MAX_NAME_BYTES)?;
            let platform = bounded_text(&mut bytes, MAX_PLATFORM_BYTES)?;
            let local = match byte(&mut bytes)? {
                0 => false,
                1 => true,
                _ => return Err("Control linked-file roster invalid"),
            };
            devices.push(ControlFileDevice {
                id,
                name,
                platform,
                local,
            });
        }
        if !bytes.is_empty() {
            return Err("Control linked-file trailing fields");
        }
        let roster = Self { owner, devices };
        roster.validate(local)?;
        Ok(roster)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ControlFilePhase {
    Prepared = 0,
    AwaitingAcceptance = 1,
    Sending = 2,
    FinishDispatched = 3,
    ReceiverSavedCleanupPending = 4,
    Completed = 5,
    LocalStoppedRemoteUnconfirmed = 6,
    Unresolved = 7,
}
impl ControlFilePhase {
    pub fn parse(value: u8) -> Result<Self, &'static str> {
        Ok(match value {
            0 => Self::Prepared,
            1 => Self::AwaitingAcceptance,
            2 => Self::Sending,
            3 => Self::FinishDispatched,
            4 => Self::ReceiverSavedCleanupPending,
            5 => Self::Completed,
            6 => Self::LocalStoppedRemoteUnconfirmed,
            7 => Self::Unresolved,
            _ => return Err("Control linked-file receipt phase invalid"),
        })
    }
    pub fn durable_terminal(self) -> bool {
        matches!(
            self,
            Self::ReceiverSavedCleanupPending
                | Self::Completed
                | Self::LocalStoppedRemoteUnconfirmed
                | Self::Unresolved
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlFileReceipt {
    pub offer_id: String,
    pub account: String,
    pub device: String,
    pub size: u64,
    pub sha256: String,
    pub acknowledged: u64,
    pub phase: ControlFilePhase,
}
impl ControlFileReceipt {
    fn validate(&self) -> Result<(), &'static str> {
        if !hex(&self.offer_id, 32)
            || !hex(&self.account, 64)
            || !hex(&self.device, 64)
            || !hex(&self.sha256, 64)
            || self.acknowledged > self.size
            || matches!(
                self.phase,
                ControlFilePhase::Prepared | ControlFilePhase::AwaitingAcceptance
            ) && self.acknowledged != 0
            || matches!(
                self.phase,
                ControlFilePhase::FinishDispatched
                    | ControlFilePhase::ReceiverSavedCleanupPending
                    | ControlFilePhase::Completed
            ) && self.acknowledged != self.size
        {
            return Err("Control linked-file receipt invalid");
        }
        Ok(())
    }
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.offer_id.as_bytes());
        out.extend_from_slice(self.account.as_bytes());
        out.extend_from_slice(self.device.as_bytes());
        out.extend_from_slice(&self.size.to_be_bytes());
        out.extend_from_slice(self.sha256.as_bytes());
        out.extend_from_slice(&self.acknowledged.to_be_bytes());
        out.push(self.phase as u8);
    }
    fn decode(input: &mut impl Read) -> Result<Self, &'static str> {
        let receipt = Self {
            offer_id: fixed::<32>(input)?,
            account: fixed::<64>(input)?,
            device: fixed::<64>(input)?,
            size: u64_field(input)?,
            sha256: fixed::<64>(input)?,
            acknowledged: u64_field(input)?,
            phase: ControlFilePhase::parse(byte(input)?)?,
        };
        receipt.validate()?;
        Ok(receipt)
    }
    /// Ordered phase stream check for existing original observation
    /// consumers. Status-only queries may skip already persisted phases;
    /// a different offer/account/device/digest is never the same receipt.
    pub fn validate_next(&self, before: &Self) -> Result<(), &'static str> {
        self.validate()?;
        before.validate()?;
        if self == before {
            return Ok(());
        }
        use ControlFilePhase::*;
        if self.offer_id != before.offer_id
            || self.account != before.account
            || self.device != before.device
            || self.size != before.size
            || self.sha256 != before.sha256
            || self.acknowledged < before.acknowledged
            || !matches!(
                (before.phase, self.phase),
                (Prepared, AwaitingAcceptance | Unresolved)
                    | (AwaitingAcceptance, Sending | Unresolved)
                    // Live intermediate acknowledgements are monotonic observations,
                    // not additional durable phase records.
                    | (Sending, Sending | FinishDispatched | Unresolved)
                    | (FinishDispatched, ReceiverSavedCleanupPending | Unresolved)
                    | (ReceiverSavedCleanupPending, Completed)
                    | (Unresolved, LocalStoppedRemoteUnconfirmed)
            )
        {
            return Err("Original Control linked-file receipt changed");
        }
        Ok(())
    }
}

/// A positively recorded original reservation that failed before Prepared
/// and before any session admission. This is not a transfer receipt and
/// cannot be interpreted as remote completion or a permission to replay.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u8)]
pub enum ControlFileFailureReason{OwnerChanged=1,Cancelled=2,JournalUnavailable=3,LanesUnavailable=4,SourceInvalid=5,ReservationStorage=6}
impl ControlFileFailureReason {
    pub fn parse(value:u8)->Result<Self,&'static str>{Ok(match value{
        1=>Self::OwnerChanged,2=>Self::Cancelled,3=>Self::JournalUnavailable,
        4=>Self::LanesUnavailable,5=>Self::SourceInvalid,6=>Self::ReservationStorage,
        _=>return Err("Control file failure reason invalid"),
    })}
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct ControlFileFailure{
    pub offer_id:String,pub account:String,pub device:String,pub size:u64,pub sha256:String,
    pub reason:ControlFileFailureReason,
    /// Exact bounded journal capacity when observed; all 255 means unknown.
    pub pending:u8,pub exhausted:u8,pub free:u8,
}
impl ControlFileFailure{
    fn validate(&self)->Result<(),&'static str>{
        let known=self.pending<=4&&self.exhausted<=4&&self.free<=4
            &&self.pending as u16+self.exhausted as u16+self.free as u16==4;
        let unknown=self.pending==255&&self.exhausted==255&&self.free==255;
        if !hex(&self.offer_id,32)||!hex(&self.account,64)||!hex(&self.device,64)||!hex(&self.sha256,64)
            ||!(known||unknown)||self.reason==ControlFileFailureReason::LanesUnavailable&&(!known||self.free!=0){
            return Err("Control file nonadmission evidence invalid");
        }
        Ok(())
    }
    fn encode(&self,out:&mut Vec<u8>){
        out.extend_from_slice(self.offer_id.as_bytes());out.extend_from_slice(self.account.as_bytes());
        out.extend_from_slice(self.device.as_bytes());out.extend_from_slice(&self.size.to_be_bytes());
        out.extend_from_slice(self.sha256.as_bytes());out.extend_from_slice(&[self.reason as u8,self.pending,self.exhausted,self.free]);
    }
    fn decode(input:&mut impl Read)->Result<Self,&'static str>{
        let value=Self{offer_id:fixed::<32>(input)?,account:fixed::<64>(input)?,device:fixed::<64>(input)?,
            size:u64_field(input)?,sha256:fixed::<64>(input)?,reason:ControlFileFailureReason::parse(byte(input)?)?,
            pending:byte(input)?,exhausted:byte(input)?,free:byte(input)?};value.validate()?;Ok(value)
    }
}

/// Active is an actual retained Provider actor, never a synthetic inference
/// from a persisted phase. A completed live receipt still has to retire.
/// Durable is only an exact original retained terminal/local-debt receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlFileObservation {
    Retained {
        offer_id: String,
        cancellation_requested: bool,
        cancellation_dispatched: bool,
        receipt: Option<ControlFileReceipt>,
    },
    Durable(ControlFileReceipt),
    NotAdmitted(ControlFileFailure),
}
impl ControlFileObservation {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Retained {
                offer_id,
                cancellation_requested,
                cancellation_dispatched,
                receipt,
            } => {
                if !hex(offer_id, 32) || *cancellation_dispatched && !*cancellation_requested {
                    return Err("Control retained offer invalid");
                }
                if let Some(receipt) = receipt {
                    receipt.validate()?;
                    if &receipt.offer_id != offer_id {
                        return Err("Original Control linked-file receipt changed");
                    }
                }
            }
            Self::Durable(receipt) => {
                receipt.validate()?;
                if !receipt.phase.durable_terminal() {
                    return Err("Original Control receipt does not prove actor retirement");
                }
            }
            Self::NotAdmitted(failure)=>failure.validate()?,
        }
        Ok(())
    }
    pub fn encode(&self) -> Result<Vec<u8>, &'static str> {
        self.validate()?;
        let mut out = Vec::with_capacity(MAX_OBSERVATION_BYTES);
        match self {
            Self::Retained {
                offer_id,
                cancellation_requested,
                cancellation_dispatched,
                receipt,
            } => {
                out.push(1);
                out.extend_from_slice(offer_id.as_bytes());
                out.push(
                    u8::from(*cancellation_requested) | (u8::from(*cancellation_dispatched) << 1),
                );
                out.push(u8::from(receipt.is_some()));
                if let Some(receipt) = receipt {
                    receipt.encode(&mut out);
                }
            }
            Self::Durable(receipt) => {
                out.push(2);
                receipt.encode(&mut out);
            }
            Self::NotAdmitted(failure)=>{out.push(3);failure.encode(&mut out);}
        }
        Ok(out)
    }
    pub fn decode(mut bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() > MAX_OBSERVATION_BYTES {
            return Err("Control linked-file receipt exceeds bound");
        }
        let observation = match byte(&mut bytes)? {
            1 => {
                let offer_id = fixed::<32>(&mut bytes)?;
                let flags = byte(&mut bytes)?;
                if flags & !3 != 0 {
                    return Err("Control retained offer invalid");
                }
                let receipt = match byte(&mut bytes)? {
                    0 => None,
                    1 => Some(ControlFileReceipt::decode(&mut bytes)?),
                    _ => return Err("Control retained offer invalid"),
                };
                Self::Retained {
                    offer_id,
                    cancellation_requested: flags & 1 != 0,
                    cancellation_dispatched: flags & 2 != 0,
                    receipt,
                }
            }
            2 => Self::Durable(ControlFileReceipt::decode(&mut bytes)?),
            3 => Self::NotAdmitted(ControlFileFailure::decode(&mut bytes)?),
            _ => return Err("Control linked-file observation unavailable"),
        };
        if !bytes.is_empty() {
            return Err("Control linked-file trailing fields");
        }
        observation.validate()?;
        Ok(observation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_nonadmission_wire_is_distinct_and_validates_lane_counts(){
        let failure=ControlFileFailure{offer_id:"a".repeat(32),account:"b".repeat(64),device:"c".repeat(64),size:8,sha256:"d".repeat(64),
            reason:ControlFileFailureReason::LanesUnavailable,pending:4,exhausted:0,free:0};
        let value=ControlFileObservation::NotAdmitted(failure.clone());let bytes=value.encode().unwrap();
        assert_eq!(bytes[0],3);assert_eq!(ControlFileObservation::decode(&bytes).unwrap(),value);
        assert!(ControlFileObservation::decode(&bytes[..bytes.len()-1]).is_err());
        let mut invalid=failure.clone();invalid.free=1;assert!(ControlFileObservation::NotAdmitted(invalid).encode().is_err());
        let mut invalid=failure;invalid.pending=255;invalid.exhausted=255;invalid.free=255;
        assert!(ControlFileObservation::NotAdmitted(invalid).encode().is_err());
    }
    fn selected() -> ControlFileSelection {
        ControlFileSelection {
            owner: "a".repeat(64),
            device: "b".repeat(64),
        }
    }
    fn offered() -> TransferOffer {
        TransferOffer {
            id: "c".repeat(32),
            file_name: "owned-fixture.bin".into(),
            size: 4096,
            sha256: "d".repeat(64),
        }
    }

    #[test]
    fn mode6_and_mode7_exact_frame_no_paths_or_trailing_bytes() {
        for command in [
            ControlFileMetadataCommand::Roster,
            ControlFileMetadataCommand::Review(selected()),
            ControlFileMetadataCommand::Status {
                selection: selected(),
                offer_id: offered().id,
            },
        ] {
            let mut wire = Vec::new();
            command.write(&mut wire).unwrap();
            assert_eq!(
                ControlFileMetadataCommand::read(&mut wire.as_slice()).unwrap(),
                command
            );
            let mut extra = wire.clone();
            let len = u32::from_be_bytes(extra[..4].try_into().unwrap()) + 1;
            extra[..4].copy_from_slice(&len.to_be_bytes());
            extra.push(0);
            assert!(ControlFileMetadataCommand::read(&mut extra.as_slice()).is_err());
            assert!(ControlFileMetadataCommand::read(&mut &wire[..wire.len() - 1]).is_err());
        }
        for command in [
            ControlFileAction::Start {
                selection: selected(),
                review: "e".repeat(64),
                offer: offered(),
            },
            ControlFileAction::Cancel {
                selection: selected(),
                offer_id: offered().id,
            },
        ] {
            let mut wire = Vec::new();
            command.write(&mut wire).unwrap();
            assert_eq!(
                ControlFileAction::read(&mut wire.as_slice()).unwrap(),
                command
            );
            let mut extra = wire.clone();
            let len = u32::from_be_bytes(extra[..4].try_into().unwrap()) + 1;
            extra[..4].copy_from_slice(&len.to_be_bytes());
            extra.push(0);
            assert!(ControlFileAction::read(&mut extra.as_slice()).is_err());
            assert!(ControlFileAction::read(&mut &wire[..wire.len() - 1]).is_err());
        }
        let mut bad = offered();
        bad.file_name = "../not-a-source-path".into();
        let mut untouched = Vec::new();
        assert!(
            ControlFileAction::Start {
                selection: selected(),
                review: "e".repeat(64),
                offer: bad
            }
            .write(&mut untouched)
            .is_err()
        );
        assert!(untouched.is_empty());
    }

    #[test]
    fn roster_exact_local_order_and_provider_bounds() {
        let local = "a".repeat(64);
        let roster = ControlFileRoster {
            owner: "d".repeat(64),
            devices: vec![
                ControlFileDevice {
                    id: local.clone(),
                    name: "Owned desktop".into(),
                    platform: "linux".into(),
                    local: true,
                },
                ControlFileDevice {
                    id: "b".repeat(64),
                    name: "Owned phone".into(),
                    platform: "android".into(),
                    local: false,
                },
            ],
        };
        let bytes = roster.encode(&local).unwrap();
        assert_eq!(ControlFileRoster::decode(&bytes, &local).unwrap(), roster);
        assert!(ControlFileRoster::decode(&bytes, &"c".repeat(64)).is_err());
        let mut duplicate = roster.clone();
        duplicate.devices.push(duplicate.devices[1].clone());
        assert!(duplicate.encode(&local).is_err());
    }

    #[test]
    fn live_sending_progress_is_monotonic_and_same_original_only() {
        let offer = offered();
        let sending = ControlFileReceipt {
            offer_id: offer.id.clone(),
            account: "a".repeat(64),
            device: "b".repeat(64),
            size: offer.size,
            sha256: offer.sha256,
            acknowledged: 0,
            phase: ControlFilePhase::Sending,
        };
        assert!(sending.size > 1);
        let progress = ControlFileReceipt { acknowledged: 1, ..sending.clone() };
        assert!(progress.validate_next(&sending).is_ok());
        assert!(progress.validate_next(&progress).is_ok());
        assert!(sending.validate_next(&progress).is_err());
        let invalid = [
            ControlFileReceipt { offer_id: "e".repeat(32), ..progress.clone() },
            ControlFileReceipt { account: "c".repeat(64), ..progress.clone() },
            ControlFileReceipt { device: "c".repeat(64), ..progress.clone() },
            ControlFileReceipt { sha256: "c".repeat(64), ..progress.clone() },
            ControlFileReceipt { size: progress.size + 1, ..progress.clone() },
            ControlFileReceipt { acknowledged: progress.size + 1, ..progress.clone() },
            ControlFileReceipt { phase: ControlFilePhase::Completed, acknowledged: progress.size, ..progress.clone() },
        ];
        assert!(invalid.iter().all(|next| next.validate_next(&sending).is_err()));
        let finish = ControlFileReceipt {
            phase: ControlFilePhase::FinishDispatched,
            acknowledged: sending.size,
            ..sending.clone()
        };
        assert!(finish.validate_next(&progress).is_ok());
        assert!(progress.validate_next(&finish).is_err());
    }

    #[test]
    fn actual_owner_retirement_not_inferred_from_phase_or_eof() {
        let offer = offered();
        let prepared = ControlFileReceipt {
            offer_id: offer.id.clone(),
            account: "a".repeat(64),
            device: "b".repeat(64),
            size: offer.size,
            sha256: offer.sha256,
            acknowledged: 0,
            phase: ControlFilePhase::Prepared,
        };
        let pending = ControlFileObservation::Retained {
            offer_id: offer.id.clone(),
            cancellation_requested: false,
            cancellation_dispatched: false,
            receipt: None,
        };
        let active = ControlFileObservation::Retained {
            offer_id: offer.id.clone(),
            cancellation_requested: true,
            cancellation_dispatched: true,
            receipt: Some(prepared.clone()),
        };
        let unresolved = ControlFileReceipt {
            phase: ControlFilePhase::Unresolved,
            ..prepared.clone()
        };
        let retired = ControlFileObservation::Durable(unresolved);
        for observation in [pending, active, retired] {
            let bytes = observation.encode().unwrap();
            assert_eq!(ControlFileObservation::decode(&bytes).unwrap(), observation);
            assert!(ControlFileObservation::decode(&bytes[..bytes.len() - 1]).is_err());
        }
        assert!(
            ControlFileObservation::Durable(prepared.clone())
                .encode()
                .is_err()
        );
        let fake_complete = ControlFileReceipt {
            phase: ControlFilePhase::Completed,
            acknowledged: prepared.size,
            ..prepared.clone()
        };
        assert!(fake_complete.validate_next(&prepared).is_err());
        assert!(
            ControlFileObservation::Retained {
                offer_id: offer.id,
                cancellation_requested: false,
                cancellation_dispatched: true,
                receipt: None
            }
            .encode()
            .is_err()
        );
    }
}
