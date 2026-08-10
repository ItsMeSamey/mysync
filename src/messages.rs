//! Hypercore 11 wire messages.
//!
//! These types mirror `lib/messages.js` in Hypercore 11.35.1.  The encoding is
//! deliberately kept in this crate instead of depending on the old
//! `hypercore_schema` request/proof model, because the Hypercore 11 protocol
//! added manifest exchange, request priorities, seek padding and additional
//! upgrade nodes.

use compact_encoding::{CompactEncoding, EncodingError, take_array, write_slice};
use hypercore_schema::Node;

use crate::crypto::Manifest;

const MAX_COMPACT_ARRAY_LEN: usize = 0x100000;

fn checked_len(len: u64, what: &'static str) -> Result<usize, EncodingError> {
    usize::try_from(len).map_err(|_| EncodingError::invalid_data(what))
}


fn decode_node_array(buffer: &[u8]) -> Result<(Vec<Node>, &[u8]), EncodingError> {
    let (len, mut rest) = u64::decode(buffer)?;
    let len = checked_len(len, "node array too large")?;
    if len > MAX_COMPACT_ARRAY_LEN {
        return Err(EncodingError::invalid_data("node array is too large"));
    }
    // Each node is two non-empty compact uints plus a fixed 32-byte hash.
    // Reject impossible counts before reserving attacker-controlled capacity.
    if len > rest.len() / 34 {
        return Err(EncodingError::invalid_data("node array exceeds message length"));
    }
    let mut nodes = Vec::with_capacity(len);
    for _ in 0..len {
        let (index, next) = u64::decode(rest)?;
        let (length, next) = u64::decode(next)?;
        let (hash, next) = take_array::<32>(next)?;
        nodes.push(Node::new(index, hash.to_vec(), length));
        rest = next;
    }
    Ok((nodes, rest))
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
    let (encoded_len, rest) = u64::decode(buffer)?;
    if encoded_len == 0 {
        return Ok((None, rest));
    }
    let len = checked_len(encoded_len, "optional buffer too large")?;
    if rest.len() < len {
        return Err(EncodingError::invalid_data("optional buffer exceeds message length"));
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
        let (flags, rest) = u64::decode(buffer)?;
        let (capability, rest) = take_array::<32>(rest)?;
        Ok((Self { seeks: flags & 1 != 0, capability }, rest))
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
        Ok(self.index.encoded_size()? + self.nodes.encoded_size()?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = self.index.encode(buffer)?;
        self.nodes.encode(rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (index, rest) = u64::decode(buffer)?;
        let (nodes, rest) = u64::decode(rest)?;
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
    pub const fn new(bytes: u64) -> Self { Self { bytes, padding: 0 } }
}

impl CompactEncoding for RequestSeek {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(self.bytes.encoded_size()? + self.padding.encoded_size()?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = self.bytes.encode(buffer)?;
        self.padding.encode(rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (bytes, rest) = u64::decode(buffer)?;
        let (padding, rest) = u64::decode(rest)?;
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
        Ok(self.start.encoded_size()? + self.length.encoded_size()?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = self.start.encode(buffer)?;
        self.length.encode(rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (start, rest) = u64::decode(buffer)?;
        let (length, rest) = u64::decode(rest)?;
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
        let mut size = 0u64.encoded_size()? + self.id.encoded_size()? + self.fork.encoded_size()?;
        if let Some(v) = &self.block { size += v.encoded_size()?; }
        if let Some(v) = &self.hash { size += v.encoded_size()?; }
        if let Some(v) = &self.seek { size += v.encoded_size()?; }
        if let Some(v) = &self.upgrade { size += v.encoded_size()?; }
        if self.priority != 0 { size += self.priority.encoded_size()?; }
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
        rest = self.id.encode(rest)?;
        rest = self.fork.encode(rest)?;
        if let Some(v) = &self.block { rest = v.encode(rest)?; }
        if let Some(v) = &self.hash { rest = v.encode(rest)?; }
        if let Some(v) = &self.seek { rest = v.encode(rest)?; }
        if let Some(v) = &self.upgrade { rest = v.encode(rest)?; }
        if self.priority != 0 { rest = self.priority.encode(rest)?; }
        Ok(rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (flags, rest) = u64::decode(buffer)?;
        let (id, rest) = u64::decode(rest)?;
        let (fork, mut rest) = u64::decode(rest)?;
        let block = if flags & 1 != 0 { let (v, r) = RequestBlock::decode(rest)?; rest = r; Some(v) } else { None };
        let hash = if flags & 2 != 0 { let (v, r) = RequestBlock::decode(rest)?; rest = r; Some(v) } else { None };
        let seek = if flags & 4 != 0 { let (v, r) = RequestSeek::decode(rest)?; rest = r; Some(v) } else { None };
        let upgrade = if flags & 8 != 0 { let (v, r) = RequestUpgrade::decode(rest)?; rest = r; Some(v) } else { None };
        let priority = if flags & 32 != 0 { let (v, r) = u64::decode(rest)?; rest = r; v } else { 0 };
        Ok((Self { id, fork, block, hash, seek, upgrade, manifest: flags & 16 != 0, priority }, rest))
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
    Ok(v.index.encoded_size()? + optional_buffer_size(&v.value)? + v.nodes.encoded_size()?)
}
fn encode_data_block<'a>(v: &DataBlock, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
    let rest = v.index.encode(buffer)?;
    let rest = encode_optional_buffer(&v.value, rest)?;
    v.nodes.encode(rest)
}
fn decode_data_block(buffer: &[u8]) -> Result<(DataBlock, &[u8]), EncodingError> {
    let (index, rest) = u64::decode(buffer)?;
    // `dataBlock.value` is `c.buffer` in Hypercore JS, not `c.optionalBuffer`.
    // The byte representation uses the same length prefix, but zero means an
    // empty buffer here. Do not collapse an empty Hypercore block into `None`.
    let (value, rest) = decode_optional_buffer(rest)?;
    let value = Some(value.unwrap_or_default());
    let (nodes, rest) = decode_node_array(rest)?;
    Ok((DataBlock { index, value, nodes }, rest))
}

fn data_hash_size(v: &DataHash) -> Result<usize, EncodingError> {
    Ok(v.index.encoded_size()? + v.nodes.encoded_size()?)
}
fn encode_data_hash<'a>(v: &DataHash, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
    let rest = v.index.encode(buffer)?;
    v.nodes.encode(rest)
}
fn decode_data_hash(buffer: &[u8]) -> Result<(DataHash, &[u8]), EncodingError> {
    let (index, rest) = u64::decode(buffer)?;
    let (nodes, rest) = decode_node_array(rest)?;
    Ok((DataHash { index, nodes }, rest))
}

fn data_seek_size(v: &DataSeek) -> Result<usize, EncodingError> {
    Ok(v.bytes.encoded_size()? + v.nodes.encoded_size()?)
}
fn encode_data_seek<'a>(v: &DataSeek, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
    let rest = v.bytes.encode(buffer)?;
    v.nodes.encode(rest)
}
fn decode_data_seek(buffer: &[u8]) -> Result<(DataSeek, &[u8]), EncodingError> {
    let (bytes, rest) = u64::decode(buffer)?;
    let (nodes, rest) = decode_node_array(rest)?;
    Ok((DataSeek { bytes, nodes }, rest))
}

fn data_upgrade_size(v: &DataUpgrade) -> Result<usize, EncodingError> {
    Ok(v.start.encoded_size()? + v.length.encoded_size()? + v.nodes.encoded_size()?
        + v.additional_nodes.encoded_size()? + optional_buffer_size(&v.signature)?)
}
fn encode_data_upgrade<'a>(v: &DataUpgrade, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
    let rest = v.start.encode(buffer)?;
    let rest = v.length.encode(rest)?;
    let rest = v.nodes.encode(rest)?;
    let rest = v.additional_nodes.encode(rest)?;
    encode_optional_buffer(&v.signature, rest)
}
fn decode_data_upgrade(buffer: &[u8]) -> Result<(DataUpgrade, &[u8]), EncodingError> {
    let (start, rest) = u64::decode(buffer)?;
    let (length, rest) = u64::decode(rest)?;
    let (nodes, rest) = decode_node_array(rest)?;
    let (additional_nodes, rest) = decode_node_array(rest)?;
    let (signature, rest) = decode_optional_buffer(rest)?;
    Ok((DataUpgrade { start, length, nodes, additional_nodes, signature }, rest))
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
        let mut size = 0u64.encoded_size()? + self.request.encoded_size()? + self.fork.encoded_size()?;
        if let Some(v) = &self.block { size += data_block_size(v)?; }
        if let Some(v) = &self.hash { size += data_hash_size(v)?; }
        if let Some(v) = &self.seek { size += data_seek_size(v)?; }
        if let Some(v) = &self.upgrade { size += data_upgrade_size(v)?; }
        if let Some(v) = &self.manifest { size += v.encoded_size()?; }
        Ok(size)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let flags: u64 = (if self.block.is_some() { 1 } else { 0 })
            | (if self.hash.is_some() { 2 } else { 0 })
            | (if self.seek.is_some() { 4 } else { 0 })
            | (if self.upgrade.is_some() { 8 } else { 0 })
            | (if self.manifest.is_some() { 16 } else { 0 });
        let mut rest = flags.encode(buffer)?;
        rest = self.request.encode(rest)?;
        rest = self.fork.encode(rest)?;
        if let Some(v) = &self.block { rest = encode_data_block(v, rest)?; }
        if let Some(v) = &self.hash { rest = encode_data_hash(v, rest)?; }
        if let Some(v) = &self.seek { rest = encode_data_seek(v, rest)?; }
        if let Some(v) = &self.upgrade { rest = encode_data_upgrade(v, rest)?; }
        if let Some(v) = &self.manifest { rest = v.encode(rest)?; }
        Ok(rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (flags, rest) = u64::decode(buffer)?;
        let (request, rest) = u64::decode(rest)?;
        let (fork, mut rest) = u64::decode(rest)?;
        let block = if flags & 1 != 0 { let (v, r) = decode_data_block(rest)?; rest = r; Some(v) } else { None };
        let hash = if flags & 2 != 0 { let (v, r) = decode_data_hash(rest)?; rest = r; Some(v) } else { None };
        let seek = if flags & 4 != 0 { let (v, r) = decode_data_seek(rest)?; rest = r; Some(v) } else { None };
        let upgrade = if flags & 8 != 0 { let (v, r) = decode_data_upgrade(rest)?; rest = r; Some(v) } else { None };
        let manifest = if flags & 16 != 0 { let (v, r) = Manifest::decode(rest)?; rest = r; Some(v) } else { None };
        Ok((Self { request, fork, block, hash, seek, upgrade, manifest }, rest))
    }
}

/// Wire cancellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireCancel { /// Request id to cancel.
    pub request: u64 }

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
    fn encoded_size(&self) -> Result<usize, EncodingError> { self.request.encoded_size() }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> { self.request.encode(buffer) }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> { let (request, rest) = u64::decode(buffer)?; Ok((Self { request }, rest)) }
}

impl CompactEncoding for WireWant {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(self.start.encoded_size()? + self.length.encoded_size()? + if self.any { 1u64.encoded_size()? } else { 0 })
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = self.start.encode(buffer)?;
        let rest = self.length.encode(rest)?;
        if self.any { 1u64.encode(rest) } else { Ok(rest) }
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (start, rest) = u64::decode(buffer)?;
        let (length, rest) = u64::decode(rest)?;
        if rest.is_empty() { return Ok((Self { start, length, any: false }, rest)); }
        let (flags, rest) = u64::decode(rest)?;
        Ok((Self { start, length, any: flags & 1 != 0 }, rest))
    }
}

impl CompactEncoding for WireRange {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(0u64.encoded_size()? + self.start.encoded_size()? + if self.length == 1 { 0 } else { self.length.encoded_size()? })
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let flags: u64 = (if self.drop { 1 } else { 0 }) | (if self.length == 1 { 2 } else { 0 });
        let rest = flags.encode(buffer)?;
        let rest = self.start.encode(rest)?;
        if self.length == 1 { Ok(rest) } else { self.length.encode(rest) }
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (flags, rest) = u64::decode(buffer)?;
        let (start, rest) = u64::decode(rest)?;
        if flags & 2 != 0 { return Ok((Self { drop: flags & 1 != 0, start, length: 1 }, rest)); }
        let (length, rest) = u64::decode(rest)?;
        Ok((Self { drop: flags & 1 != 0, start, length }, rest))
    }
}

impl CompactEncoding for WireSync {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(0u64.encoded_size()? + self.fork.encoded_size()? + self.length.encoded_size()? + self.remote_length.encoded_size()?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let flags: u64 = (if self.can_upgrade { 1 } else { 0 }) | (if self.uploading { 2 } else { 0 })
            | (if self.downloading { 4 } else { 0 }) | (if self.has_manifest { 8 } else { 0 })
            | (if self.allow_push { 16 } else { 0 });
        let rest = flags.encode(buffer)?;
        let rest = self.fork.encode(rest)?;
        let rest = self.length.encode(rest)?;
        self.remote_length.encode(rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (flags, rest) = u64::decode(buffer)?;
        let (fork, rest) = u64::decode(rest)?;
        let (length, rest) = u64::decode(rest)?;
        let (remote_length, rest) = u64::decode(rest)?;
        Ok((Self { fork, length, remote_length, can_upgrade: flags & 1 != 0, uploading: flags & 2 != 0,
            downloading: flags & 4 != 0, has_manifest: flags & 8 != 0, allow_push: flags & 16 != 0 }, rest))
    }
}

impl CompactEncoding for WireReorgHint {
    fn encoded_size(&self) -> Result<usize, EncodingError> { Ok(self.from.encoded_size()? + self.to.encoded_size()? + self.ancestors.encoded_size()?) }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = self.from.encode(buffer)?; let rest = self.to.encode(rest)?; self.ancestors.encode(rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (from, rest) = u64::decode(buffer)?; let (to, rest) = u64::decode(rest)?; let (ancestors, rest) = u64::decode(rest)?;
        Ok((Self { from, to, ancestors }, rest))
    }
}

impl CompactEncoding for WireExtension {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        // `message` is `c.raw`: no length prefix because it consumes the remainder.
        Ok(self.name.encoded_size()? + self.message.len())
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = self.name.encode(buffer)?; write_slice(&self.message, rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (name, rest) = String::decode(buffer)?;
        Ok((Self { name, message: rest.to_vec() }, &[]))
    }
}

impl CompactEncoding for WireNoData {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        // JS always emits the flags uint, even when `reason` is zero. Older
        // peers may omit it, which the decoder accepts below.
        Ok(self.request.encoded_size()? + 0u64.encoded_size()?
            + if self.reason == 0 { 0 } else { self.reason.encoded_size()? })
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = self.request.encode(buffer)?;
        let rest = (if self.reason == 0 { 0u64 } else { 1u64 }).encode(rest)?;
        if self.reason == 0 { Ok(rest) } else { self.reason.encode(rest) }
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (request, rest) = u64::decode(buffer)?;
        if rest.is_empty() { return Ok((Self { request, reason: 0 }, rest)); }
        let (flags, rest) = u64::decode(rest)?;
        if flags & 1 == 0 { return Ok((Self { request, reason: 0 }, rest)); }
        let (reason, rest) = u64::decode(rest)?;
        Ok((Self { request, reason }, rest))
    }
}

impl CompactEncoding for WireBitfield {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        // JS c.uint32array prefixes the number of elements, then writes the
        // little-endian u32 payload.
        let count = self.bitfield.len();
        let byte_len = count.checked_mul(4).ok_or_else(|| EncodingError::invalid_data("bitfield too large"))?;
        Ok(self.start.encoded_size()? + count.encoded_size()? + byte_len)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let count = self.bitfield.len();
        let byte_len = count.checked_mul(4).ok_or_else(|| EncodingError::invalid_data("bitfield too large"))?;
        let mut rest = self.start.encode(buffer)?;
        rest = count.encode(rest)?;
        if rest.len() < byte_len { return Err(EncodingError::invalid_data("bitfield output buffer too small")); }
        for (chunk, word) in rest[..byte_len].chunks_exact_mut(4).zip(&self.bitfield) { chunk.copy_from_slice(&word.to_le_bytes()); }
        Ok(&mut rest[byte_len..])
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (start, rest) = u64::decode(buffer)?;
        let (count, rest) = usize::decode(rest)?;
        let byte_len = count.checked_mul(4).ok_or_else(|| EncodingError::invalid_data("bitfield too large"))?;
        if rest.len() < byte_len { return Err(EncodingError::invalid_data("invalid uint32array")); }
        let mut bitfield = Vec::with_capacity(count);
        for chunk in rest[..byte_len].chunks_exact(4) { bitfield.push(u32::from_le_bytes(chunk.try_into().expect("exact chunk"))); }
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
    fn proof_node_count_cannot_exceed_message_bytes() {
        let mut encoded = vec![0; u64::MAX.encoded_size().unwrap()];
        u64::MAX.encode(&mut encoded).unwrap();
        assert!(decode_node_array(&encoded).is_err());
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
        let block = DataBlock { index: 7, value: Some(vec![]), nodes: vec![] };
        let mut encoded = vec![0u8; data_block_size(&block).unwrap()];
        let rest = encode_data_block(&block, &mut encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(encoded, vec![7, 0, 0]);
        let (decoded, rest) = decode_data_block(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded, DataBlock { index: 7, value: Some(vec![]), nodes: vec![] });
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
