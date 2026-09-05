use compact_encoding::{
    CompactEncoding, FixedWidthEncoding, FixedWidthU32, as_array_mut, get_slices_checked,
    get_slices_mut_checked, map_decode, take_array_mut,
};
use futures::future::Either;
use std::convert::TryFrom;

use crate::common::{BitfieldUpdate, Store, StoreInfo, StoreInfoInstruction};
use crate::crypto::Manifest;
use crate::tree::MerkleTreeChangeset;
use crate::{HypercoreError, PartialKeypair};

use hypercore_schema::Node;

pub(crate) mod entry;
mod header;

pub(crate) use entry::{Entry, EntryTreeUpgrade};
#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
pub(crate) use header::HeaderHints;
pub(crate) use header::{ExternalHeader, Header, HeaderDescriptor, HeaderTree};

pub(crate) const MAX_OPLOG_ENTRIES_BYTE_SIZE: u64 = 65536;
pub(crate) const MAX_EXTERNAL_HEADER_BYTES: u64 = 64 * 1024 * 1024;
const HEADER_SIZE: usize = 4096;

// NB: we use the word "leader" to describe the 8 byte part put before a chunk of data that
// contains 4 byte checksum, then a 30 bit unsigned integer, then a "header bit" and a "partial
// bit"
const CRC_SIZE: usize = 4;
const LEN_PARTIAL_AND_HEADER_INFO_SIZE: usize = 4;
const LEADER_SIZE: usize = CRC_SIZE + LEN_PARTIAL_AND_HEADER_INFO_SIZE;

type InsertHeaderOutcome = ([bool; 2], Box<[StoreInfo]>, u64);

/// Oplog.
///
/// There are two memory areas for an `Header` in `RandomAccessStorage`: one is the current
/// and one is the older. Which one is used depends on the value stored in the eigth byte's
/// eight bit of the stored headers.
#[derive(Debug, Clone)]
pub(crate) struct Oplog {
    header_bits: [bool; 2],
    pub(crate) entries_length: u64,
    pub(crate) entries_byte_length: u64,
    external_header_length: u64,
}

/// Oplog create header outcome
#[derive(Debug)]
pub(crate) struct OplogCreateHeaderOutcome {
    pub(crate) header: Header,
    pub(crate) infos_to_flush: Box<[StoreInfo]>,
}

/// Oplog append outcome. Only the tree portion of the logical header can change
/// while appending a Merkle changeset, so retaining a full Header here would
/// duplicate unrelated user data on every append.
#[derive(Debug)]
pub(crate) struct OplogAppendOutcome {
    pub(crate) tree: HeaderTree,
    pub(crate) infos_to_flush: Box<[StoreInfo]>,
}

/// Oplog open outcome
#[derive(Debug)]
pub(crate) struct OplogOpenOutcome {
    pub(crate) oplog: Oplog,
    pub(crate) header: Header,
    pub(crate) infos_to_flush: Box<[StoreInfo]>,
    pub(crate) entries: Option<Box<[Entry]>>,
}

impl OplogOpenOutcome {
    pub(crate) fn new(oplog: Oplog, header: Header, infos_to_flush: Box<[StoreInfo]>) -> Self {
        Self {
            oplog,
            header,
            infos_to_flush,
            entries: None,
        }
    }
    pub(crate) fn from_create_header_outcome(
        oplog: Oplog,
        create_header_outcome: OplogCreateHeaderOutcome,
    ) -> Self {
        Self {
            oplog,
            header: create_header_outcome.header,
            infos_to_flush: create_header_outcome.infos_to_flush,
            entries: None,
        }
    }
}

#[repr(usize)]
enum OplogSlot {
    FirstHeader = 0,
    SecondHeader = HEADER_SIZE,
    Entries = HEADER_SIZE * 2,
}

#[derive(Debug)]
struct ValidateLeaderOutcome<'a> {
    state: &'a [u8],
    rest: &'a [u8],
    header_bit: bool,
    partial_bit: bool,
}

// The first set of bits is [1, 0], see `get_next_header_oplog_slot_and_bit_value` for how
// they change.
const INITIAL_HEADER_BITS: [bool; 2] = [true, false];

#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
pub(crate) type LegacyOplogOpen = Option<(Header, Box<[Entry]>)>;

impl Oplog {
    /// Decode the legacy filesystem oplog used by hypercore-storage migration 0.
    ///
    /// The JS migration intentionally ignores the old CRC words and stops at
    /// the first incomplete/invalid entry. Normal core open remains strict and
    /// continues validating checksums through [`Oplog::open`].
    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn open_legacy_migration(
        oplog: &[u8],
        external_headers: &[u8],
    ) -> Result<LegacyOplogOpen, HypercoreError> {
        fn decode_leader(buffer: &[u8]) -> Option<ValidateLeaderOutcome<'_>> {
            let leader = buffer.get(..LEADER_SIZE)?;
            let combined = u32::from_le_bytes(leader[CRC_SIZE..LEADER_SIZE].try_into().ok()?);
            let len = usize::try_from(combined >> 2).ok()?;
            let data = buffer.get(LEADER_SIZE..LEADER_SIZE.checked_add(len)?)?;
            if len == 0 {
                return None;
            }
            Some(ValidateLeaderOutcome {
                header_bit: combined & 1 == 1,
                partial_bit: combined & 2 == 2,
                state: data,
                rest: buffer.get(LEADER_SIZE + len..)?,
            })
        }

        fn decode_header(buffer: &[u8]) -> Option<ValidateLeaderOutcome<'_>> {
            let outcome = decode_leader(buffer)?;
            Header::decode_descriptor(outcome.state).ok()?;
            Some(outcome)
        }

        let h1 = oplog.get(..HEADER_SIZE).and_then(decode_header);
        let h2 = oplog
            .get(HEADER_SIZE..HEADER_SIZE * 2)
            .and_then(decode_header);
        let (header_state, current_header_bit) = match (h1, h2) {
            (None, None) => return Ok(None),
            (Some(h1), None) => (h1.state, h1.header_bit),
            (None, Some(h2)) => (h2.state, h2.header_bit),
            (Some(h1), Some(h2)) => {
                if h1.header_bit == h2.header_bit {
                    (h1.state, false)
                } else {
                    (h2.state, true)
                }
            }
        };

        let header = Self::resolve_header(header_state, external_headers)?;
        let mut rest = oplog.get(HEADER_SIZE * 2..).unwrap_or_default();
        let mut decoded = Vec::new();
        while let Some(outcome) = decode_leader(rest) {
            if outcome.header_bit != current_header_bit {
                break;
            }
            let Ok((entry, _)) = Entry::decode(outcome.state) else {
                break;
            };
            decoded.push((entry, outcome.partial_bit));
            rest = outcome.rest;
        }
        while decoded.last().is_some_and(|(_, partial)| *partial) {
            decoded.pop();
        }
        Ok(Some((
            header,
            decoded
                .into_iter()
                .map(|(entry, _)| entry)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        )))
    }

    /// Encode a complete logical header into a fresh oplog image.
    ///
    /// Corestore stores the logical header fields as records rather than the
    /// legacy Rust/RandomAccess oplog pages. The native Corestore adapter uses
    /// this helper to materialize the existing in-memory storage interface
    /// without duplicating the oplog framing format.
    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn materialize_header_infos(
        header: &Header,
    ) -> Result<Box<[StoreInfo]>, HypercoreError> {
        let (_, infos, _) = Self::insert_header(header, 0, INITIAL_HEADER_BITS, true, 0)?;
        Ok(infos)
    }

    /// Opens an existing Oplog from existing byte buffer or creates a new one.
    pub(crate) fn open(
        key: &Option<[u8; 32]>,
        key_pair: &Option<PartialKeypair>,
        manifest: &Option<Manifest>,
        compat: bool,
        explicit_compat: bool,
        require_existing: bool,
        infos: Option<&[StoreInfo]>,
    ) -> Result<Either<Box<[StoreInfoInstruction]>, OplogOpenOutcome>, HypercoreError> {
        let Some(infos) = infos else {
            return Ok(Either::Left(
                vec![
                    StoreInfoInstruction::new_all_content(Store::Oplog),
                    StoreInfoInstruction::new_all_content(Store::Header),
                ]
                .into_boxed_slice(),
            ));
        };

        let existing = infos
            .iter()
            .find(|info| info.store == Store::Oplog)
            .and_then(|info| info.data.as_deref())
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Missing oplog contents while opening core".into(),
            })?;
        let external_headers = infos
            .iter()
            .find(|info| info.store == Store::Header)
            .and_then(|info| info.data.as_deref())
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Missing external-header contents while opening core".into(),
            })?;
        let external_header_length = external_headers.len() as u64;

        // First read and validate both headers stored in the existing oplog.
        let h1_outcome = if let Some(h1) =
            existing.get(OplogSlot::FirstHeader as usize..OplogSlot::SecondHeader as usize)
        {
            Self::validate_header_leader(h1)?
        } else {
            None
        };
        let h2_outcome = if let Some(h2) =
            existing.get(OplogSlot::SecondHeader as usize..OplogSlot::Entries as usize)
        {
            Self::validate_header_leader(h2)?
        } else {
            None
        };

        // Depending on what is stored, select the current header using the same two-bit
        // generation scheme as the JS oplog. External headers are resolved from the sibling
        // `header` store before the core is exposed.
        let mut outcome = if let Some(h1_outcome) = h1_outcome {
            let (header_state, header_bits) = if let Some(h2_outcome) = h2_outcome {
                let header_bits = [h1_outcome.header_bit, h2_outcome.header_bit];
                let state = if header_bits[0] == header_bits[1] {
                    h1_outcome.state
                } else {
                    h2_outcome.state
                };
                (state, header_bits)
            } else {
                (
                    h1_outcome.state,
                    [h1_outcome.header_bit, h1_outcome.header_bit],
                )
            };
            let header = Self::resolve_header(header_state, external_headers)?;
            OplogOpenOutcome::new(
                Oplog {
                    header_bits,
                    entries_length: 0,
                    entries_byte_length: 0,
                    external_header_length,
                },
                header,
                Box::new([]),
            )
        } else if let Some(h2_outcome) = h2_outcome {
            // A lone second slot is valid and supported by JS.
            let header_bits = [!h2_outcome.header_bit, h2_outcome.header_bit];
            let header = Self::resolve_header(h2_outcome.state, external_headers)?;
            OplogOpenOutcome::new(
                Oplog {
                    header_bits,
                    entries_length: 0,
                    entries_byte_length: 0,
                    external_header_length,
                },
                header,
                Box::new([]),
            )
        } else if require_existing {
            return Err(HypercoreError::EmptyStorage {
                store: Store::Oplog,
            });
        } else if key.is_some() || key_pair.is_some() || manifest.is_some() {
            Self::fresh(
                *key,
                key_pair.clone(),
                manifest.clone(),
                compat,
                explicit_compat,
                external_header_length,
            )?
        } else {
            return Err(HypercoreError::EmptyStorage {
                store: Store::Oplog,
            });
        };

        if existing.len() > OplogSlot::Entries as usize {
            let mut entries_buff = get_slices_checked(existing, OplogSlot::Entries as usize)?.1;
            let current_header_bit = outcome.oplog.get_current_header_bit();
            let mut decoded = Vec::new();
            while let Some(entry_outcome) = Self::validate_leader(entries_buff)? {
                if entry_outcome.header_bit != current_header_bit {
                    break;
                }
                let Ok((entry, _)) = Entry::decode(entry_outcome.state) else {
                    break;
                };
                let byte_length = LEADER_SIZE
                    .checked_add(entry_outcome.state.len())
                    .and_then(|length| u64::try_from(length).ok())
                    .ok_or_else(|| HypercoreError::CorruptStorage {
                        store: Store::Oplog,
                        context: Some("Recovered oplog entry length overflow".into()),
                    })?;
                decoded.push((entry, entry_outcome.partial_bit, byte_length));
                entries_buff = entry_outcome.rest;
            }

            while decoded.last().is_some_and(|(_, partial, _)| *partial) {
                decoded.pop();
            }

            outcome.oplog.entries_length =
                u64::try_from(decoded.len()).map_err(|_| HypercoreError::CorruptStorage {
                    store: Store::Oplog,
                    context: Some("Recovered oplog entry count overflow".into()),
                })?;
            outcome.oplog.entries_byte_length =
                decoded.iter().try_fold(0u64, |total, (_, _, length)| {
                    total
                        .checked_add(*length)
                        .ok_or_else(|| HypercoreError::CorruptStorage {
                            store: Store::Oplog,
                            context: Some("Recovered oplog byte length overflow".into()),
                        })
                })?;
            let entries = decoded
                .into_iter()
                .map(|(entry, _, _)| entry)
                .collect::<Vec<_>>();
            outcome.entries = Some(entries.into_boxed_slice());
        }
        Ok(Either::Right(outcome))
    }

    fn resolve_header(state: &[u8], external_headers: &[u8]) -> Result<Header, HypercoreError> {
        match Header::decode_descriptor(state)?.0 {
            HeaderDescriptor::Inline(header) => Ok(header),
            HeaderDescriptor::External(external) => {
                let start = usize::try_from(external.start).map_err(|_| {
                    HypercoreError::InvalidOperation {
                        context: "External header offset does not fit this platform".into(),
                    }
                })?;
                let length = usize::try_from(external.length).map_err(|_| {
                    HypercoreError::InvalidOperation {
                        context: "External header length does not fit this platform".into(),
                    }
                })?;
                let end =
                    start
                        .checked_add(length)
                        .ok_or_else(|| HypercoreError::InvalidOperation {
                            context: "External header range overflow".into(),
                        })?;
                let encoded = external_headers.get(start..end).ok_or_else(|| {
                    HypercoreError::InvalidOperation {
                        context: format!(
                            "External header range {start}..{end} exceeds header store length {}",
                            external_headers.len()
                        ),
                    }
                })?;
                match Header::decode_descriptor(encoded)?.0 {
                    HeaderDescriptor::Inline(header) => Ok(header),
                    HeaderDescriptor::External(_) => Err(HypercoreError::InvalidOperation {
                        context: "Nested external oplog headers are invalid".into(),
                    }),
                }
            }
        }
    }

    /// Appends an upgraded changeset to the Oplog.
    pub(crate) fn append_changeset(
        &mut self,
        changeset: &MerkleTreeChangeset,
        bitfield_update: Option<BitfieldUpdate>,
        atomic: bool,
        header: &Header,
    ) -> Result<OplogAppendOutcome, HypercoreError> {
        let mut tree = header.tree.clone();
        let entry = self.update_tree_with_changeset(changeset, bitfield_update, &mut tree)?;

        Ok(OplogAppendOutcome {
            tree,
            infos_to_flush: self.append_entries(&[entry], atomic)?,
        })
    }

    pub(crate) fn update_header_with_changeset(
        &self,
        changeset: &MerkleTreeChangeset,
        bitfield_update: Option<BitfieldUpdate>,
        header: &mut Header,
    ) -> Result<Entry, HypercoreError> {
        self.update_tree_with_changeset(changeset, bitfield_update, &mut header.tree)
    }

    fn update_tree_with_changeset(
        &self,
        changeset: &MerkleTreeChangeset,
        bitfield_update: Option<BitfieldUpdate>,
        tree: &mut HeaderTree,
    ) -> Result<Entry, HypercoreError> {
        let tree_nodes: Vec<Node> = changeset.nodes.clone();
        let entry: Entry = if changeset.upgraded {
            let hash = changeset
                .hash
                .as_ref()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "upgraded changeset has no root hash".into(),
                })?;
            // JS permits the advanced `append(..., { writable: true })` path to
            // commit an unsigned local head. `c.buffer` represents a null signature
            // as a zero-length field, which is the empty boxed slice here.
            let signature = changeset.signature.clone().unwrap_or_default();
            tree.root_hash = hash.clone();
            tree.signature = signature.clone();
            tree.length = changeset.length;
            tree.fork = changeset.fork;

            Entry {
                user_data: None,
                tree_nodes,
                tree_upgrade: Some(EntryTreeUpgrade {
                    fork: changeset.fork,
                    ancestors: changeset.ancestors,
                    length: changeset.length,
                    signature,
                }),
                bitfield: bitfield_update,
            }
        } else {
            Entry {
                user_data: None,
                tree_nodes,
                tree_upgrade: None,
                bitfield: bitfield_update,
            }
        };
        Ok(entry)
    }

    /// Clears a segment, returns infos to write to storage.
    pub(crate) fn clear(
        &mut self,
        start: u64,
        end: u64,
    ) -> Result<Box<[StoreInfo]>, HypercoreError> {
        let entry: Entry = Entry {
            user_data: None,
            tree_nodes: vec![],
            tree_upgrade: None,
            bitfield: Some(BitfieldUpdate {
                drop: true,
                start,
                length: end - start,
            }),
        };
        self.append_entries(&[entry], false)
    }

    /// Writes a fresh logical header checkpoint without consuming pending oplog entries.
    ///
    /// This is used for header/auth durability barriers whose semantics must not
    /// publish or discard unrelated journal entries. The generated oplog truncate
    /// keeps the complete current entry suffix intact.
    pub(crate) fn checkpoint_header(
        &mut self,
        header: &Header,
    ) -> Result<Box<[StoreInfo]>, HypercoreError> {
        let (new_header_bits, infos, external_header_length) = Self::insert_header(
            header,
            self.entries_byte_length,
            self.header_bits,
            false,
            self.external_header_length,
        )?;
        self.header_bits = new_header_bits;
        self.external_header_length = external_header_length;
        Ok(infos)
    }

    /// Flushes pending changes, returns infos to write to storage.
    pub(crate) fn flush(
        &mut self,
        header: &Header,
        clear_traces: bool,
    ) -> Result<Box<[StoreInfo]>, HypercoreError> {
        let mut prefix = Vec::new();
        if clear_traces {
            // Secret-key removal must also remove stale external headers.
            self.external_header_length = 0;
            prefix.push(StoreInfo::new_truncate(Store::Header, 0));
        }

        let (new_header_bits, infos_to_flush, external_header_length) = if clear_traces {
            let (first_bits, first_infos, first_external_length) = Self::insert_header(
                header,
                0,
                self.header_bits,
                true,
                self.external_header_length,
            )?;
            let mut combined = first_infos.into_vec();
            // Both insertions produce the same oplog truncate. Keep only the second one.
            combined.pop();
            let (second_bits, second_infos, second_external_length) =
                Self::insert_header(header, 0, first_bits, true, first_external_length)?;
            combined.extend(second_infos);
            (
                second_bits,
                combined.into_boxed_slice(),
                second_external_length,
            )
        } else {
            Self::insert_header(
                header,
                0,
                self.header_bits,
                false,
                self.external_header_length,
            )?
        };

        prefix.extend(infos_to_flush);
        self.entries_byte_length = 0;
        self.entries_length = 0;
        self.header_bits = new_header_bits;
        self.external_header_length = external_header_length;
        Ok(prefix.into_boxed_slice())
    }

    /// Appends a batch of entries to the Oplog.
    fn append_entries(
        &mut self,
        batch: &[Entry],
        atomic: bool,
    ) -> Result<Box<[StoreInfo]>, HypercoreError> {
        let len = batch.len();
        let header_bit = self.get_current_header_bit();

        let mut size = len * LEADER_SIZE;

        for e in batch.iter() {
            size += e.encoded_size()?;
        }

        let mut buffer = vec![0; size];
        let mut rest = buffer.as_mut_slice();
        for (i, entry) in batch.iter().enumerate() {
            let partial_bit: bool = atomic && i < len - 1;
            rest = encode_with_leader(entry, partial_bit, header_bit, rest)?;
        }
        let index = OplogSlot::Entries as u64 + self.entries_byte_length;
        self.entries_length += len as u64;
        self.entries_byte_length += size as u64;

        Ok(vec![StoreInfo::new_content_owned(
            Store::Oplog,
            index,
            buffer.into_boxed_slice(),
        )]
        .into_boxed_slice())
    }

    fn fresh(
        key: Option<[u8; 32]>,
        key_pair: Option<PartialKeypair>,
        manifest: Option<Manifest>,
        compat: bool,
        explicit_compat: bool,
        external_header_length: u64,
    ) -> Result<OplogOpenOutcome, HypercoreError> {
        let entries_length = 0;
        let entries_byte_length = 0;
        let header = Header::new(key, key_pair, manifest, compat, explicit_compat)?;
        let (header_bits, infos_to_flush, external_header_length) = Self::insert_header(
            &header,
            entries_byte_length,
            INITIAL_HEADER_BITS,
            false,
            external_header_length,
        )?;
        let oplog = Oplog {
            header_bits,
            entries_length,
            entries_byte_length,
            external_header_length,
        };
        Ok(OplogOpenOutcome::from_create_header_outcome(
            oplog,
            OplogCreateHeaderOutcome {
                header,
                infos_to_flush,
            },
        ))
    }

    fn insert_header(
        header: &Header,
        entries_byte_length: u64,
        current_header_bits: [bool; 2],
        clear_traces: bool,
        external_header_length: u64,
    ) -> Result<InsertHeaderOutcome, HypercoreError> {
        let (oplog_slot, header_bit) =
            Oplog::get_next_header_oplog_slot_and_bit_value(&current_header_bits);
        let mut new_header_bits = current_header_bits;
        match oplog_slot {
            OplogSlot::FirstHeader => new_header_bits[0] = header_bit,
            OplogSlot::SecondHeader => new_header_bits[1] = header_bit,
            OplogSlot::Entries => {
                return Err(HypercoreError::InvalidOperation {
                    context: "Oplog selected entries slot for a header write".into(),
                });
            }
        }

        let header_size = header.encoded_size()?;
        let mut header_bytes = vec![0u8; header_size];
        let rest = header.encode(&mut header_bytes)?;
        debug_assert!(rest.is_empty());

        let mut infos = Vec::with_capacity(3);
        let (payload, next_external_header_length) =
            if LEADER_SIZE + header_bytes.len() > HEADER_SIZE {
                let length =
                    u64::try_from(header_bytes.len()).map_err(|_| HypercoreError::BadArgument {
                        context: "External oplog header is too large".into(),
                    })?;
                let start = external_header_length;
                let end = start
                    .checked_add(length)
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "External oplog header offset overflow".into(),
                    })?;
                infos.push(StoreInfo::new_content_owned(
                    Store::Header,
                    start,
                    header_bytes.into_boxed_slice(),
                ));
                (
                    Header::encode_external_descriptor(ExternalHeader { start, length })?,
                    end,
                )
            } else {
                (header_bytes, external_header_length)
            };

        let record_size = LEADER_SIZE + payload.len();
        if record_size > HEADER_SIZE {
            return Err(HypercoreError::BadArgument {
                context: "External oplog header descriptor exceeds header page".into(),
            });
        }
        let size = if clear_traces {
            HEADER_SIZE
        } else {
            record_size
        };
        let mut buffer = vec![0u8; size];
        encode_bytes_with_leader(&payload, false, header_bit, &mut buffer)?;

        infos.push(StoreInfo::new_content_owned(
            Store::Oplog,
            oplog_slot as u64,
            buffer.into_boxed_slice(),
        ));
        infos.push(StoreInfo::new_truncate(
            Store::Oplog,
            OplogSlot::Entries as u64 + entries_byte_length,
        ));
        Ok((
            new_header_bits,
            infos.into_boxed_slice(),
            next_external_header_length,
        ))
    }

    /// Validates that leader at given index is valid, and returns header and partial bits and
    /// `State` for the header/entry that the leader was for.
    fn validate_leader(buffer: &[u8]) -> Result<Option<ValidateLeaderOutcome<'_>>, HypercoreError> {
        if buffer.len() < 8 {
            return Ok(None);
        }
        let ((stored_checksum, combined), data_buff) =
            map_decode!(buffer, [FixedWidthU32<'_>, FixedWidthU32<'_>]);

        let Ok(len) = usize::try_from(combined >> 2) else {
            return Ok(None);
        };

        if len == 0 || data_buff.len() < len {
            return Ok(None);
        }

        // The checksum covers the encoded length/metadata word plus exactly the
        // declared payload bytes. A torn or corrupted record must not be accepted
        // as valid oplog state merely because its compact payload still decodes.
        let mut hasher = crc32fast::Hasher::new();
        // Hash the exact encoded bytes, rather than re-encoding `combined`, so
        // validation stays correct if compact-encoding's fixed-width byte order
        // differs from the host or changes independently of this module.
        hasher.update(&buffer[CRC_SIZE..LEADER_SIZE]);
        hasher.update(&data_buff[..len]);
        if hasher.finalize() != stored_checksum {
            return Ok(None);
        }

        let header_bit = combined & 1 == 1;
        let partial_bit = combined & 2 == 2;

        Ok(Some(ValidateLeaderOutcome {
            header_bit,
            partial_bit,
            state: &data_buff[..len],
            rest: &data_buff[len..],
        }))
    }

    fn validate_header_leader(
        buffer: &[u8],
    ) -> Result<Option<ValidateLeaderOutcome<'_>>, HypercoreError> {
        let Some(outcome) = Self::validate_leader(buffer)? else {
            return Ok(None);
        };
        if Header::decode_descriptor(outcome.state).is_err() {
            return Ok(None);
        }
        Ok(Some(outcome))
    }

    /// Gets the current header bit
    fn get_current_header_bit(&self) -> bool {
        self.header_bits[0] != self.header_bits[1]
    }

    /// Based on given header_bits, determines if saving the header should be done to the first
    /// header slot or the second header slot and the bit that it should get.
    fn get_next_header_oplog_slot_and_bit_value(header_bits: &[bool; 2]) -> (OplogSlot, bool) {
        // Writing a header to the disk is most efficient when only one area is saved.
        // This makes it a bit less obvious to find out which of the headers is older
        // and which newer. The bits indicate the header slot index in this way:
        //
        // [true, false] => [false, false] => [false, true] => [true, true] => [true, false] ...
        //      First    =>     Second     =>     First     =>    Second    =>    First
        if header_bits[0] != header_bits[1] {
            // First slot
            (OplogSlot::FirstHeader, !header_bits[0])
        } else {
            // Second slot
            (OplogSlot::SecondHeader, !header_bits[1])
        }
    }
}

/// Create a header. 30 bits are the length plus two bits for "partial" and "header" info
fn build_len_and_info_header(
    data_length: usize,
    header_bit: bool,
    partial_bit: bool,
) -> Result<u32, HypercoreError> {
    let data_length = u32::try_from(data_length).map_err(|_| HypercoreError::BadArgument {
        context: "oplog record length exceeds u32".into(),
    })?;
    const MASK: u32 = (3u32).rotate_right(2);
    if MASK & data_length != 0 {
        return Err(HypercoreError::BadArgument {
            context: "oplog record length exceeds 30-bit wire limit".into(),
        });
    }
    let partial_bit = if partial_bit { 2 } else { 0 };
    let header_bit = if header_bit { 1 } else { 0 };
    Ok((data_length << 2) | header_bit | partial_bit)
}

fn write_leader_parts(
    header_bit: bool,
    partial_bit: bool,
    crc_zone: &mut [u8; CRC_SIZE],
    len_and_meta_zone: &mut [u8; LEN_PARTIAL_AND_HEADER_INFO_SIZE],
    data: &[u8],
) -> Result<(), HypercoreError> {
    // first we write the length and partial data
    let len_and_info = build_len_and_info_header(data.len(), header_bit, partial_bit)?;
    (len_and_info.as_fixed_width()).encode(len_and_meta_zone)?;
    // next we hash the new header info along with the data
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(len_and_meta_zone);
    hasher.update(data);
    hasher.finalize().as_fixed_width().encode(crc_zone)?;
    Ok(())
}

fn encode_bytes_with_leader<'a>(
    data: &[u8],
    partial_bit: bool,
    header_bit: bool,
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], HypercoreError> {
    let (leader_bytes, data_and_rest) = take_array_mut::<LEADER_SIZE>(buffer)?;
    let (data_buff, rest) = get_slices_mut_checked(data_and_rest, data.len())?;
    data_buff.copy_from_slice(data);
    let (crc_zone, len_and_meta_zone) = get_slices_mut_checked(leader_bytes, CRC_SIZE)?;
    write_leader_parts(
        header_bit,
        partial_bit,
        as_array_mut::<CRC_SIZE>(crc_zone)?,
        as_array_mut::<LEN_PARTIAL_AND_HEADER_INFO_SIZE>(len_and_meta_zone)?,
        data_buff,
    )?;
    Ok(rest)
}

fn encode_with_leader<'a>(
    thing: &impl CompactEncoding,
    partial_bit: bool,
    header_bit: bool,
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], HypercoreError> {
    let (leader_bytes, data_and_rest) = take_array_mut::<LEADER_SIZE>(buffer)?;
    let enc_size = thing.encoded_size()?;
    let (data_buff, rest) = get_slices_mut_checked(data_and_rest, enc_size)?;
    let (crc_zone, len_and_meta_zone) = get_slices_mut_checked(leader_bytes, CRC_SIZE)?;
    thing.encode(data_buff)?;
    write_leader_parts(
        header_bit,
        partial_bit,
        as_array_mut::<CRC_SIZE>(crc_zone)?,
        as_array_mut::<LEN_PARTIAL_AND_HEADER_INFO_SIZE>(len_and_meta_zone)?,
        data_buff,
    )?;
    Ok(rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::StoreInfoType;

    #[test]
    fn header_checkpoint_preserves_pending_oplog_suffix() {
        let header = Header::new(Some([7; 32]), None, None, false, false).unwrap();
        let mut oplog = Oplog {
            header_bits: INITIAL_HEADER_BITS,
            entries_length: 3,
            entries_byte_length: 123,
            external_header_length: 0,
        };

        let infos = oplog.checkpoint_header(&header).unwrap();

        assert_eq!(oplog.entries_length, 3);
        assert_eq!(oplog.entries_byte_length, 123);
        assert!(infos.iter().any(|info| {
            info.store == Store::Oplog
                && info.info_type == StoreInfoType::Size
                && info.index == OplogSlot::Entries as u64 + 123
        }));
    }

    #[test]
    fn leader_decode_clamps_state_to_declared_record() {
        let first_payload = [1u8, 2, 3];
        let second_payload = [4u8, 5];
        let mut first = vec![0; LEADER_SIZE + first_payload.len()];
        let mut second = vec![0; LEADER_SIZE + second_payload.len()];
        assert!(
            encode_bytes_with_leader(&first_payload, false, true, &mut first)
                .unwrap()
                .is_empty()
        );
        assert!(
            encode_bytes_with_leader(&second_payload, false, true, &mut second)
                .unwrap()
                .is_empty()
        );
        let mut combined = first;
        combined.extend_from_slice(&second);
        let decoded = Oplog::validate_leader(&combined).unwrap().unwrap();
        assert_eq!(decoded.state, first_payload);
        assert_eq!(decoded.rest, second);
    }

    #[test]
    fn leader_decode_rejects_invalid_crc() {
        let payload = [1u8, 2, 3];
        let mut encoded = vec![0; LEADER_SIZE + payload.len()];
        assert!(
            encode_bytes_with_leader(&payload, false, true, &mut encoded)
                .unwrap()
                .is_empty()
        );
        encoded[0] ^= 0xff;
        assert!(Oplog::validate_leader(&encoded).unwrap().is_none());
    }

    #[test]
    fn malformed_header_payload_is_treated_as_missing_slot() {
        let payload = [0xff];
        let mut encoded = vec![0; LEADER_SIZE + payload.len()];
        assert!(
            encode_bytes_with_leader(&payload, false, true, &mut encoded)
                .unwrap()
                .is_empty()
        );
        assert!(Oplog::validate_header_leader(&encoded).unwrap().is_none());
    }
}
