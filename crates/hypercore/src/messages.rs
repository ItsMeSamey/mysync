//! Hypercore 11 wire messages.
//!
//! These types mirror `lib/messages.js` in Hypercore 11.35.2.  The encoding is
//! deliberately kept in this crate instead of depending on the old
//! `hypercore_schema` request/proof model, because the Hypercore 11 protocol
//! added manifest exchange, request priorities, seek padding and additional
//! upgrade nodes.

use compact_encoding::{CompactEncoding, EncodingError, take_array, write_slice};
use hypercore_schema::Node;

use crate::{
    crypto::Manifest,
    encoding::{encode_uint, uint_encoded_size},
    tree::MAX_TREE_INDEX,
};

const MAX_COMPACT_ARRAY_LEN: usize = 0x100000;

fn checked_len(len: u64, what: &'static str) -> Result<usize, EncodingError> {
    usize::try_from(len).map_err(|_| EncodingError::invalid_data(what))
}

fn decode_node_array(buffer: &[u8]) -> Result<(Vec<Node>, &[u8]), EncodingError> {
    let (len, mut rest) = crate::encoding::decode_uint(buffer)?;
    let len = checked_len(len, "node array too large")?;
    if len > MAX_COMPACT_ARRAY_LEN {
        return Err(EncodingError::invalid_data("node array is too large"));
    }
    // Each node is two non-empty compact uints plus a fixed 32-byte hash.
    // Reject impossible counts before reserving attacker-controlled capacity.
    if len > rest.len() / 34 {
        return Err(EncodingError::invalid_data(
            "node array exceeds message length",
        ));
    }
    let mut nodes = Vec::with_capacity(len);
    for _ in 0..len {
        let (index, next) = crate::encoding::decode_uint(rest)?;
        if index > MAX_TREE_INDEX {
            return Err(EncodingError::invalid_data(
                "node index exceeds Merkle storage address space",
            ));
        }
        let (length, next) = crate::encoding::decode_uint(next)?;
        let (hash, next) = take_array::<32>(next)?;
        nodes.push(Node::new(index, hash.to_vec(), length));
        rest = next;
    }
    Ok((nodes, rest))
}

fn node_array_size(nodes: &[Node]) -> Result<usize, EncodingError> {
    let mut size = uint_encoded_size(nodes.len() as u64)?;
    for node in nodes {
        if node.hash.len() != 32 {
            return Err(EncodingError::invalid_data("node hash must be 32 bytes"));
        }
        size += uint_encoded_size(node.index)? + uint_encoded_size(node.length)? + 32;
    }
    Ok(size)
}

fn encode_node_array<'a>(
    nodes: &[Node],
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    let mut rest = encode_uint(nodes.len() as u64, buffer)?;
    for node in nodes {
        if node.hash.len() != 32 {
            return Err(EncodingError::invalid_data("node hash must be 32 bytes"));
        }
        rest = encode_uint(node.index, rest)?;
        rest = encode_uint(node.length, rest)?;
        rest = write_slice(&node.hash, rest)?;
    }
    Ok(rest)
}

fn optional_buffer_size(value: &Option<Vec<u8>>) -> Result<usize, EncodingError> {
    // compact-encoding optionalBuffer is encoded like a normal buffer, with
    // a zero length reserved for null (so an empty buffer also decodes as null).
    match value {
        None => 0u64.encoded_size(),
        Some(value) => (value.len() as u64).encoded_size().map(|n| n + value.len()),
    }
}

fn encode_optional_buffer<'a>(
    value: &Option<Vec<u8>>,
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    match value {
        None => 0u64.encode(buffer),
        Some(value) => {
            let rest = (value.len() as u64).encode(buffer)?;
            write_slice(value, rest)
        }
    }
}

fn decode_optional_buffer(buffer: &[u8]) -> Result<(Option<Vec<u8>>, &[u8]), EncodingError> {
    let (encoded_len, rest) = crate::encoding::decode_uint(buffer)?;
    if encoded_len == 0 {
        return Ok((None, rest));
    }
    let len = checked_len(encoded_len, "optional buffer too large")?;
    if rest.len() < len {
        return Err(EncodingError::invalid_data(
            "optional buffer exceeds message length",
        ));
    }
    Ok((Some(rest[..len].to_vec()), &rest[len..]))
}

/// Initial per-core replication handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireHandshake {
    /// Whether the peer supports seek requests.
    pub seeks: bool,
    /// Hypercore replication capability.
    pub capability: [u8; 32],
}

impl CompactEncoding for WireHandshake {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok((self.seeks as u64).encoded_size()? + 32)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = (self.seeks as u64).encode(buffer)?;
        write_slice(&self.capability, rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (flags, rest) = crate::encoding::decode_uint(buffer)?;
        let (capability, rest) = take_array::<32>(rest)?;
        Ok((
            Self {
                seeks: flags & 1 != 0,
                capability,
            },
            rest,
        ))
    }
}

/// Block/hash request descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestBlock {
    /// Block or flat-tree node index.
    pub index: u64,
    /// Number of parent proof nodes already known by the requester.
    pub nodes: u64,
}

impl CompactEncoding for RequestBlock {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(uint_encoded_size(self.index)? + uint_encoded_size(self.nodes)?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = encode_uint(self.index, buffer)?;
        encode_uint(self.nodes, rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (index, rest) = crate::encoding::decode_uint(buffer)?;
        let (nodes, rest) = crate::encoding::decode_uint(rest)?;
        Ok((Self { index, nodes }, rest))
    }
}

/// Byte seek request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestSeek {
    /// Byte offset to seek to.
    pub bytes: u64,
    /// Additional byte padding accepted by the requester.
    pub padding: u64,
}

impl RequestSeek {
    /// Construct a seek with no padding.
    pub const fn new(bytes: u64) -> Self {
        Self { bytes, padding: 0 }
    }
}

impl CompactEncoding for RequestSeek {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(uint_encoded_size(self.bytes)? + uint_encoded_size(self.padding)?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = encode_uint(self.bytes, buffer)?;
        encode_uint(self.padding, rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (bytes, rest) = crate::encoding::decode_uint(buffer)?;
        let (padding, rest) = crate::encoding::decode_uint(rest)?;
        Ok((Self { bytes, padding }, rest))
    }
}

/// Tree upgrade request descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestUpgrade {
    /// First block included in the requested upgrade.
    pub start: u64,
    /// Number of blocks in the requested upgrade.
    pub length: u64,
}

impl CompactEncoding for RequestUpgrade {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(uint_encoded_size(self.start)? + uint_encoded_size(self.length)?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = encode_uint(self.start, buffer)?;
        encode_uint(self.length, rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (start, rest) = crate::encoding::decode_uint(buffer)?;
        let (length, rest) = crate::encoding::decode_uint(rest)?;
        Ok((Self { start, length }, rest))
    }
}

/// Hypercore 11 wire request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireRequest {
    /// Request id scoped to the peer/channel.
    pub id: u64,
    /// Expected fork.
    pub fork: u64,
    /// Optional block request.
    pub block: Option<RequestBlock>,
    /// Optional hash-node request.
    pub hash: Option<RequestBlock>,
    /// Optional byte seek.
    pub seek: Option<RequestSeek>,
    /// Optional tree upgrade.
    pub upgrade: Option<RequestUpgrade>,
    /// Request the manifest along with the response.
    pub manifest: bool,
    /// Request priority. Zero is the default.
    pub priority: u64,
}

impl CompactEncoding for WireRequest {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        let mut size =
            0u64.encoded_size()? + uint_encoded_size(self.id)? + uint_encoded_size(self.fork)?;
        if let Some(v) = &self.block {
            size += v.encoded_size()?;
        }
        if let Some(v) = &self.hash {
            size += v.encoded_size()?;
        }
        if let Some(v) = &self.seek {
            size += v.encoded_size()?;
        }
        if let Some(v) = &self.upgrade {
            size += v.encoded_size()?;
        }
        if self.priority != 0 {
            size += uint_encoded_size(self.priority)?;
        }
        Ok(size)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let flags: u64 = (if self.block.is_some() { 1 } else { 0 })
            | (if self.hash.is_some() { 2 } else { 0 })
            | (if self.seek.is_some() { 4 } else { 0 })
            | (if self.upgrade.is_some() { 8 } else { 0 })
            | (if self.manifest { 16 } else { 0 })
            | (if self.priority != 0 { 32 } else { 0 });
        let mut rest = flags.encode(buffer)?;
        rest = encode_uint(self.id, rest)?;
        rest = encode_uint(self.fork, rest)?;
        if let Some(v) = &self.block {
            rest = v.encode(rest)?;
        }
        if let Some(v) = &self.hash {
            rest = v.encode(rest)?;
        }
        if let Some(v) = &self.seek {
            rest = v.encode(rest)?;
        }
        if let Some(v) = &self.upgrade {
            rest = v.encode(rest)?;
        }
        if self.priority != 0 {
            rest = encode_uint(self.priority, rest)?;
        }
        Ok(rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (flags, rest) = crate::encoding::decode_uint(buffer)?;
        let (id, rest) = crate::encoding::decode_uint(rest)?;
        let (fork, mut rest) = crate::encoding::decode_uint(rest)?;
        let block = if flags & 1 != 0 {
            let (v, r) = RequestBlock::decode(rest)?;
            rest = r;
            Some(v)
        } else {
            None
        };
        let hash = if flags & 2 != 0 {
            let (v, r) = RequestBlock::decode(rest)?;
            rest = r;
            Some(v)
        } else {
            None
        };
        let seek = if flags & 4 != 0 {
            let (v, r) = RequestSeek::decode(rest)?;
            rest = r;
            Some(v)
        } else {
            None
        };
        let upgrade = if flags & 8 != 0 {
            let (v, r) = RequestUpgrade::decode(rest)?;
            rest = r;
            Some(v)
        } else {
            None
        };
        let priority = if flags & 32 != 0 {
            let (v, r) = crate::encoding::decode_uint(rest)?;
            rest = r;
            v
        } else {
            0
        };
        Ok((
            Self {
                id,
                fork,
                block,
                hash,
                seek,
                upgrade,
                manifest: flags & 16 != 0,
                priority,
            },
            rest,
        ))
    }
}

/// Block proof and value response.
#[derive(Debug, Clone, PartialEq)]
pub struct DataBlock {
    /// Block index.
    pub index: u64,
    /// Block bytes. The wire field is compact-encoding `buffer`; an encoded
    /// length of zero is therefore a present, empty block, not a missing value.
    /// `None` is retained for the public proof API, but wire decoding always
    /// produces `Some`, including for empty blocks.
    pub value: Option<Vec<u8>>,
    /// Merkle proof nodes.
    pub nodes: Vec<Node>,
}

/// Hash-only proof response.
#[derive(Debug, Clone, PartialEq)]
pub struct DataHash {
    /// Flat-tree node index.
    pub index: u64,
    /// Merkle proof nodes.
    pub nodes: Vec<Node>,
}

/// Seek proof response.
#[derive(Debug, Clone, PartialEq)]
pub struct DataSeek {
    /// Byte offset represented by the proof.
    pub bytes: u64,
    /// Merkle proof nodes.
    pub nodes: Vec<Node>,
}

/// Signed tree upgrade response.
#[derive(Debug, Clone, PartialEq)]
pub struct DataUpgrade {
    /// Starting block of the proof.
    pub start: u64,
    /// Number of upgraded blocks.
    pub length: u64,
    /// Upgrade proof nodes.
    pub nodes: Vec<Node>,
    /// Additional roots required to authenticate the upgrade.
    pub additional_nodes: Vec<Node>,
    /// Encoded Hypercore signature/multisignature.
    pub signature: Option<Vec<u8>>,
}

fn data_block_size(v: &DataBlock) -> Result<usize, EncodingError> {
    let value = v
        .value
        .as_ref()
        .ok_or_else(|| EncodingError::invalid_data("Hypercore wire data block requires a value"))?;
    Ok(uint_encoded_size(v.index)?
        + uint_encoded_size(value.len() as u64)?
        + value.len()
        + node_array_size(&v.nodes)?)
}
fn encode_data_block<'a>(
    v: &DataBlock,
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    let value = v
        .value
        .as_ref()
        .ok_or_else(|| EncodingError::invalid_data("Hypercore wire data block requires a value"))?;
    let rest = encode_uint(v.index, buffer)?;
    let rest = encode_uint(value.len() as u64, rest)?;
    let rest = write_slice(value, rest)?;
    encode_node_array(&v.nodes, rest)
}
fn decode_data_block(buffer: &[u8]) -> Result<(DataBlock, &[u8]), EncodingError> {
    let (index, rest) = crate::encoding::decode_uint(buffer)?;
    // `dataBlock.value` is `c.buffer` in Hypercore JS, not `c.optionalBuffer`.
    // The byte representation uses the same length prefix, but zero means an
    // empty buffer here. Do not collapse an empty Hypercore block into `None`.
    let (value, rest) = decode_optional_buffer(rest)?;
    let value = Some(value.unwrap_or_default());
    let (nodes, rest) = decode_node_array(rest)?;
    Ok((
        DataBlock {
            index,
            value,
            nodes,
        },
        rest,
    ))
}

fn data_hash_size(v: &DataHash) -> Result<usize, EncodingError> {
    Ok(uint_encoded_size(v.index)? + node_array_size(&v.nodes)?)
}
fn encode_data_hash<'a>(v: &DataHash, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
    let rest = encode_uint(v.index, buffer)?;
    encode_node_array(&v.nodes, rest)
}
fn decode_data_hash(buffer: &[u8]) -> Result<(DataHash, &[u8]), EncodingError> {
    let (index, rest) = crate::encoding::decode_uint(buffer)?;
    let (nodes, rest) = decode_node_array(rest)?;
    Ok((DataHash { index, nodes }, rest))
}

fn data_seek_size(v: &DataSeek) -> Result<usize, EncodingError> {
    Ok(uint_encoded_size(v.bytes)? + node_array_size(&v.nodes)?)
}
fn encode_data_seek<'a>(v: &DataSeek, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
    let rest = encode_uint(v.bytes, buffer)?;
    encode_node_array(&v.nodes, rest)
}
fn decode_data_seek(buffer: &[u8]) -> Result<(DataSeek, &[u8]), EncodingError> {
    let (bytes, rest) = crate::encoding::decode_uint(buffer)?;
    let (nodes, rest) = decode_node_array(rest)?;
    Ok((DataSeek { bytes, nodes }, rest))
}

fn data_upgrade_size(v: &DataUpgrade) -> Result<usize, EncodingError> {
    Ok(uint_encoded_size(v.start)?
        + uint_encoded_size(v.length)?
        + node_array_size(&v.nodes)?
        + node_array_size(&v.additional_nodes)?
        + optional_buffer_size(&v.signature)?)
}
fn encode_data_upgrade<'a>(
    v: &DataUpgrade,
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    let rest = encode_uint(v.start, buffer)?;
    let rest = encode_uint(v.length, rest)?;
    let rest = encode_node_array(&v.nodes, rest)?;
    let rest = encode_node_array(&v.additional_nodes, rest)?;
    encode_optional_buffer(&v.signature, rest)
}
fn decode_data_upgrade(buffer: &[u8]) -> Result<(DataUpgrade, &[u8]), EncodingError> {
    let (start, rest) = crate::encoding::decode_uint(buffer)?;
    let (length, rest) = crate::encoding::decode_uint(rest)?;
    let (nodes, rest) = decode_node_array(rest)?;
    let (additional_nodes, rest) = decode_node_array(rest)?;
    let (signature, rest) = decode_optional_buffer(rest)?;
    Ok((
        DataUpgrade {
            start,
            length,
            nodes,
            additional_nodes,
            signature,
        },
        rest,
    ))
}

/// Value/proof portion of a Hypercore data response.
#[derive(Debug, Clone, PartialEq)]
pub struct Proof {
    /// Fork authenticated by this proof.
    pub fork: u64,
    /// Optional block value/proof.
    pub block: Option<DataBlock>,
    /// Optional hash proof.
    pub hash: Option<DataHash>,
    /// Optional seek proof.
    pub seek: Option<DataSeek>,
    /// Optional signed upgrade.
    pub upgrade: Option<DataUpgrade>,
    /// Optional authentication manifest.
    pub manifest: Option<Manifest>,
}

/// Full wire data message, including request id.
#[derive(Debug, Clone, PartialEq)]
pub struct WireData {
    /// Request id being answered.
    pub request: u64,
    /// Fork authenticated by this proof.
    pub fork: u64,
    /// Optional block response.
    pub block: Option<DataBlock>,
    /// Optional hash response.
    pub hash: Option<DataHash>,
    /// Optional seek response.
    pub seek: Option<DataSeek>,
    /// Optional upgrade response.
    pub upgrade: Option<DataUpgrade>,
    /// Optional manifest response.
    pub manifest: Option<Manifest>,
}

impl WireData {
    /// Discard the request id while retaining proof data.
    pub fn into_proof(self) -> Proof {
        Proof {
            fork: self.fork,
            block: self.block,
            hash: self.hash,
            seek: self.seek,
            upgrade: self.upgrade,
            manifest: self.manifest,
        }
    }
}

impl CompactEncoding for WireData {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        let mut size =
            0u64.encoded_size()? + uint_encoded_size(self.request)? + uint_encoded_size(self.fork)?;
        if let Some(v) = &self.block {
            size += data_block_size(v)?;
        }
        if let Some(v) = &self.hash {
            size += data_hash_size(v)?;
        }
        if let Some(v) = &self.seek {
            size += data_seek_size(v)?;
        }
        if let Some(v) = &self.upgrade {
            size += data_upgrade_size(v)?;
        }
        if let Some(v) = &self.manifest {
            size += v.encoded_size()?;
        }
        Ok(size)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let flags: u64 = (if self.block.is_some() { 1 } else { 0 })
            | (if self.hash.is_some() { 2 } else { 0 })
            | (if self.seek.is_some() { 4 } else { 0 })
            | (if self.upgrade.is_some() { 8 } else { 0 })
            | (if self.manifest.is_some() { 16 } else { 0 });
        let mut rest = flags.encode(buffer)?;
        rest = encode_uint(self.request, rest)?;
        rest = encode_uint(self.fork, rest)?;
        if let Some(v) = &self.block {
            rest = encode_data_block(v, rest)?;
        }
        if let Some(v) = &self.hash {
            rest = encode_data_hash(v, rest)?;
        }
        if let Some(v) = &self.seek {
            rest = encode_data_seek(v, rest)?;
        }
        if let Some(v) = &self.upgrade {
            rest = encode_data_upgrade(v, rest)?;
        }
        if let Some(v) = &self.manifest {
            rest = v.encode(rest)?;
        }
        Ok(rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (flags, rest) = crate::encoding::decode_uint(buffer)?;
        let (request, rest) = crate::encoding::decode_uint(rest)?;
        let (fork, mut rest) = crate::encoding::decode_uint(rest)?;
        let block = if flags & 1 != 0 {
            let (v, r) = decode_data_block(rest)?;
            rest = r;
            Some(v)
        } else {
            None
        };
        let hash = if flags & 2 != 0 {
            let (v, r) = decode_data_hash(rest)?;
            rest = r;
            Some(v)
        } else {
            None
        };
        let seek = if flags & 4 != 0 {
            let (v, r) = decode_data_seek(rest)?;
            rest = r;
            Some(v)
        } else {
            None
        };
        let upgrade = if flags & 8 != 0 {
            let (v, r) = decode_data_upgrade(rest)?;
            rest = r;
            Some(v)
        } else {
            None
        };
        let manifest = if flags & 16 != 0 {
            let (v, r) = Manifest::decode(rest)?;
            rest = r;
            Some(v)
        } else {
            None
        };
        Ok((
            Self {
                request,
                fork,
                block,
                hash,
                seek,
                upgrade,
                manifest,
            },
            rest,
        ))
    }
}

/// Wire cancellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireCancel {
    /// Request id to cancel.
    pub request: u64,
}

/// Peer availability range (`want`, `unwant`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireWant {
    /// First bit/block in the range.
    pub start: u64,
    /// Range length.
    pub length: u64,
    /// Accept any available subrange.
    pub any: bool,
}

/// Have/drop range advertisement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireRange {
    /// True for a dropped range, false for an available range.
    pub drop: bool,
    /// First block.
    pub start: u64,
    /// Number of blocks.
    pub length: u64,
}

/// Peer bitfield segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireBitfield {
    /// First bit represented by `bitfield`.
    pub start: u64,
    /// Packed 32-bit words.
    pub bitfield: Vec<u32>,
}

/// Replication state synchronization message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireSync {
    /// Current fork.
    pub fork: u64,
    /// Current local tree length.
    pub length: u64,
    /// Highest known remote tree length.
    pub remote_length: u64,
    /// Peer may upgrade the remote tree.
    pub can_upgrade: bool,
    /// Peer is uploading.
    pub uploading: bool,
    /// Peer is downloading.
    pub downloading: bool,
    /// Peer has the core manifest.
    pub has_manifest: bool,
    /// Peer accepts unsolicited pushes.
    pub allow_push: bool,
}

/// Reorganization hint sent on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireReorgHint {
    /// Previous length.
    pub from: u64,
    /// Replacement length.
    pub to: u64,
    /// Shared ancestor length.
    pub ancestors: u64,
}

/// Hypercore extension message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireExtension {
    /// Extension name.
    pub name: String,
    /// Raw extension payload.
    pub message: Vec<u8>,
}

/// Negative response to a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireNoData {
    /// Request id.
    pub request: u64,
    /// Optional protocol reason code (zero means unspecified).
    pub reason: u64,
}

impl CompactEncoding for WireCancel {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        uint_encoded_size(self.request)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        encode_uint(self.request, buffer)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (request, rest) = crate::encoding::decode_uint(buffer)?;
        Ok((Self { request }, rest))
    }
}

impl CompactEncoding for WireWant {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(uint_encoded_size(self.start)?
            + uint_encoded_size(self.length)?
            + if self.any { 1u64.encoded_size()? } else { 0 })
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = encode_uint(self.start, buffer)?;
        let rest = encode_uint(self.length, rest)?;
        if self.any {
            1u64.encode(rest)
        } else {
            Ok(rest)
        }
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (start, rest) = crate::encoding::decode_uint(buffer)?;
        let (length, rest) = crate::encoding::decode_uint(rest)?;
        if rest.is_empty() {
            return Ok((
                Self {
                    start,
                    length,
                    any: false,
                },
                rest,
            ));
        }
        let (flags, rest) = crate::encoding::decode_uint(rest)?;
        Ok((
            Self {
                start,
                length,
                any: flags & 1 != 0,
            },
            rest,
        ))
    }
}

impl CompactEncoding for WireRange {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(0u64.encoded_size()?
            + uint_encoded_size(self.start)?
            + if self.length == 1 {
                0
            } else {
                uint_encoded_size(self.length)?
            })
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let flags: u64 = (if self.drop { 1 } else { 0 }) | (if self.length == 1 { 2 } else { 0 });
        let rest = flags.encode(buffer)?;
        let rest = encode_uint(self.start, rest)?;
        if self.length == 1 {
            Ok(rest)
        } else {
            encode_uint(self.length, rest)
        }
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (flags, rest) = crate::encoding::decode_uint(buffer)?;
        let (start, rest) = crate::encoding::decode_uint(rest)?;
        if flags & 2 != 0 {
            return Ok((
                Self {
                    drop: flags & 1 != 0,
                    start,
                    length: 1,
                },
                rest,
            ));
        }
        let (length, rest) = crate::encoding::decode_uint(rest)?;
        Ok((
            Self {
                drop: flags & 1 != 0,
                start,
                length,
            },
            rest,
        ))
    }
}

impl CompactEncoding for WireSync {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(0u64.encoded_size()?
            + uint_encoded_size(self.fork)?
            + uint_encoded_size(self.length)?
            + uint_encoded_size(self.remote_length)?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let flags: u64 = (if self.can_upgrade { 1 } else { 0 })
            | (if self.uploading { 2 } else { 0 })
            | (if self.downloading { 4 } else { 0 })
            | (if self.has_manifest { 8 } else { 0 })
            | (if self.allow_push { 16 } else { 0 });
        let rest = flags.encode(buffer)?;
        let rest = encode_uint(self.fork, rest)?;
        let rest = encode_uint(self.length, rest)?;
        encode_uint(self.remote_length, rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (flags, rest) = crate::encoding::decode_uint(buffer)?;
        let (fork, rest) = crate::encoding::decode_uint(rest)?;
        let (length, rest) = crate::encoding::decode_uint(rest)?;
        let (remote_length, rest) = crate::encoding::decode_uint(rest)?;
        Ok((
            Self {
                fork,
                length,
                remote_length,
                can_upgrade: flags & 1 != 0,
                uploading: flags & 2 != 0,
                downloading: flags & 4 != 0,
                has_manifest: flags & 8 != 0,
                allow_push: flags & 16 != 0,
            },
            rest,
        ))
    }
}

impl CompactEncoding for WireReorgHint {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(uint_encoded_size(self.from)?
            + uint_encoded_size(self.to)?
            + uint_encoded_size(self.ancestors)?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = encode_uint(self.from, buffer)?;
        let rest = encode_uint(self.to, rest)?;
        encode_uint(self.ancestors, rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (from, rest) = crate::encoding::decode_uint(buffer)?;
        let (to, rest) = crate::encoding::decode_uint(rest)?;
        let (ancestors, rest) = crate::encoding::decode_uint(rest)?;
        Ok((
            Self {
                from,
                to,
                ancestors,
            },
            rest,
        ))
    }
}

impl CompactEncoding for WireExtension {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        // `message` is `c.raw`: no length prefix because it consumes the remainder.
        Ok(self.name.encoded_size()? + self.message.len())
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = self.name.encode(buffer)?;
        write_slice(&self.message, rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (name, rest) = crate::encoding::decode_string_lossy(buffer)?;
        Ok((
            Self {
                name,
                message: rest.to_vec(),
            },
            &[],
        ))
    }
}

impl CompactEncoding for WireNoData {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        // JS always emits the flags uint, even when `reason` is zero. Older
        // peers may omit it, which the decoder accepts below.
        Ok(uint_encoded_size(self.request)?
            + 0u64.encoded_size()?
            + if self.reason == 0 {
                0
            } else {
                uint_encoded_size(self.reason)?
            })
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = encode_uint(self.request, buffer)?;
        let rest = (if self.reason == 0 { 0u64 } else { 1u64 }).encode(rest)?;
        if self.reason == 0 {
            Ok(rest)
        } else {
            encode_uint(self.reason, rest)
        }
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (request, rest) = crate::encoding::decode_uint(buffer)?;
        if rest.is_empty() {
            return Ok((Self { request, reason: 0 }, rest));
        }
        let (flags, rest) = crate::encoding::decode_uint(rest)?;
        if flags & 1 == 0 {
            return Ok((Self { request, reason: 0 }, rest));
        }
        let (reason, rest) = crate::encoding::decode_uint(rest)?;
        Ok((Self { request, reason }, rest))
    }
}

impl CompactEncoding for WireBitfield {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        // JS c.uint32array prefixes the number of elements, then writes the
        // little-endian u32 payload.
        let count = self.bitfield.len();
        let byte_len = count
            .checked_mul(4)
            .ok_or_else(|| EncodingError::invalid_data("bitfield too large"))?;
        Ok(uint_encoded_size(self.start)? + uint_encoded_size(count as u64)? + byte_len)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let count = self.bitfield.len();
        let byte_len = count
            .checked_mul(4)
            .ok_or_else(|| EncodingError::invalid_data("bitfield too large"))?;
        let mut rest = encode_uint(self.start, buffer)?;
        rest = encode_uint(count as u64, rest)?;
        if rest.len() < byte_len {
            return Err(EncodingError::invalid_data(
                "bitfield output buffer too small",
            ));
        }
        for (chunk, word) in rest[..byte_len].chunks_exact_mut(4).zip(&self.bitfield) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        Ok(&mut rest[byte_len..])
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (start, rest) = crate::encoding::decode_uint(buffer)?;
        let (count, rest) = crate::encoding::decode_uint(rest)?;
        let count = usize::try_from(count)
            .map_err(|_| EncodingError::invalid_data("bitfield too large"))?;
        let byte_len = count
            .checked_mul(4)
            .ok_or_else(|| EncodingError::invalid_data("bitfield too large"))?;
        if rest.len() < byte_len {
            return Err(EncodingError::invalid_data("invalid uint32array"));
        }
        let mut bitfield = Vec::with_capacity(count);
        for chunk in rest[..byte_len].chunks_exact(4) {
            let mut bytes = [0u8; 4];
            bytes.copy_from_slice(chunk);
            bitfield.push(u32::from_le_bytes(bytes));
        }
        Ok((Self { start, bitfield }, &rest[byte_len..]))
    }
}

impl WireData {
    /// Attach a request id to a locally generated proof for wire transmission.
    pub fn from_proof(request: u64, proof: Proof) -> Self {
        Self {
            request,
            fork: proof.fork,
            block: proof.block,
            hash: proof.hash,
            seek: proof.seek,
            upgrade: proof.upgrade,
            manifest: proof.manifest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compact_encoding::CompactEncoding;

    #[test]
    fn node_array_rejects_unrepresentable_index_before_node_construction() {
        let mut encoded = vec![0u8; 128];
        let mut rest = 1u64.encode(&mut encoded).unwrap();
        rest = u64::MAX.encode(rest).unwrap();
        rest = 1u64.encode(rest).unwrap();
        rest[..32].fill(9);
        let unused = rest.len() - 32;
        let _ = rest;
        encoded.truncate(128 - unused);
        assert!(decode_node_array(&encoded).is_err());
    }

    #[test]
    fn proof_node_count_cannot_exceed_message_bytes() {
        let mut encoded = vec![0; u64::MAX.encoded_size().unwrap()];
        u64::MAX.encode(&mut encoded).unwrap();
        assert!(decode_node_array(&encoded).is_err());
    }

    #[test]
    fn encoders_reject_uints_javascript_cannot_represent() {
        let unsafe_uint = crate::encoding::JS_MAX_SAFE_UINT + 1;
        assert!(
            WireCancel {
                request: unsafe_uint
            }
            .encoded_size()
            .is_err()
        );
        assert!(
            RequestSeek {
                bytes: unsafe_uint,
                padding: 0
            }
            .encoded_size()
            .is_err()
        );

        let data = WireData {
            request: 0,
            fork: 0,
            block: None,
            hash: Some(DataHash {
                index: 0,
                nodes: vec![Node::new(0, vec![1; 32], unsafe_uint)],
            }),
            seek: None,
            upgrade: None,
            manifest: None,
        };
        assert!(data.encoded_size().is_err());
    }

    #[test]
    fn data_upgrade_optional_signature_is_byte_exact() {
        let upgrade = DataUpgrade {
            start: 0,
            length: 1,
            nodes: vec![],
            additional_nodes: vec![],
            signature: Some(vec![0xAA, 0xBB]),
        };
        let mut encoded = vec![0u8; data_upgrade_size(&upgrade).unwrap()];
        let rest = encode_data_upgrade(&upgrade, &mut encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(encoded, vec![0, 1, 0, 0, 2, 0xAA, 0xBB]);
        let (decoded, rest) = decode_data_upgrade(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded, upgrade);
    }

    #[test]
    fn data_block_empty_value_decodes_as_present_empty_buffer() {
        let block = DataBlock {
            index: 7,
            value: Some(vec![]),
            nodes: vec![],
        };
        let mut encoded = vec![0u8; data_block_size(&block).unwrap()];
        let rest = encode_data_block(&block, &mut encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(encoded, vec![7, 0, 0]);
        let (decoded, rest) = decode_data_block(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(
            decoded,
            DataBlock {
                index: 7,
                value: Some(vec![]),
                nodes: vec![]
            }
        );
    }

    #[test]
    fn data_block_missing_value_is_not_wire_encodable_like_javascript() {
        let data = WireData {
            request: 1,
            fork: 0,
            block: Some(DataBlock {
                index: 7,
                value: None,
                nodes: vec![],
            }),
            hash: None,
            seek: None,
            upgrade: None,
            manifest: None,
        };

        assert!(data.encoded_size().is_err());
        let mut encoded = vec![0u8; 64];
        assert!(data.encode(&mut encoded).is_err());
    }

    #[test]
    fn optional_empty_buffer_decodes_as_null_like_compact_encoding() {
        let mut encoded = [0u8; 1];
        let rest = encode_optional_buffer(&Some(vec![]), &mut encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(encoded, [0]);
        let (decoded, rest) = decode_optional_buffer(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded, None);
    }
}
