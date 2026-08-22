use compact_encoding::{
    CompactEncoding, EncodingError, decode_usize, take_array, take_array_mut, write_array,
    write_slice,
};

use super::header::KeyValue;
use crate::common::BitfieldUpdate;
use crate::encoding::MAX_COMPACT_ARRAY_LEN;
use crate::tree::MAX_TREE_INDEX;
use hypercore_schema::Node;

fn decode_tree_nodes(buffer: &[u8]) -> Result<(Vec<Node>, &[u8]), EncodingError> {
    let (len, mut rest) = decode_usize(buffer)?;
    if len > MAX_COMPACT_ARRAY_LEN {
        return Err(EncodingError::invalid_data(
            "oplog tree-node array is too large",
        ));
    }
    let mut nodes = Vec::new();
    for _ in 0..len {
        let (index, next) = crate::encoding::decode_uint(rest)?;
        if index > MAX_TREE_INDEX {
            return Err(EncodingError::invalid_data(
                "oplog tree-node index is out of range",
            ));
        }
        let (length, next) = crate::encoding::decode_uint(next)?;
        let (hash, next) = take_array::<32>(next)?;
        nodes.push(Node::new(index, hash.to_vec(), length));
        rest = next;
    }
    Ok((nodes, rest))
}

fn tree_nodes_size(nodes: &[Node]) -> Result<usize, EncodingError> {
    let mut size = crate::encoding::uint_encoded_size(nodes.len() as u64)?;
    for node in nodes {
        if node.hash.len() != 32 {
            return Err(EncodingError::invalid_data(
                "oplog tree-node hash must be 32 bytes",
            ));
        }
        size += crate::encoding::uint_encoded_size(node.index)?
            + crate::encoding::uint_encoded_size(node.length)?
            + 32;
    }
    Ok(size)
}

fn encode_tree_nodes<'a>(
    nodes: &[Node],
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    let mut rest = crate::encoding::encode_uint(nodes.len() as u64, buffer)?;
    for node in nodes {
        if node.hash.len() != 32 {
            return Err(EncodingError::invalid_data(
                "oplog tree-node hash must be 32 bytes",
            ));
        }
        rest = crate::encoding::encode_uint(node.index, rest)?;
        rest = crate::encoding::encode_uint(node.length, rest)?;
        rest = write_slice(&node.hash, rest)?;
    }
    Ok(rest)
}

/// Entry tree upgrade.
#[derive(Debug)]
pub(crate) struct EntryTreeUpgrade {
    pub(crate) fork: u64,
    pub(crate) ancestors: u64,
    pub(crate) length: u64,
    pub(crate) signature: Box<[u8]>,
}

impl CompactEncoding for EntryTreeUpgrade {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(crate::encoding::uint_encoded_size(self.fork)?
            + crate::encoding::uint_encoded_size(self.ancestors)?
            + crate::encoding::uint_encoded_size(self.length)?
            + self.signature.encoded_size()?)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = crate::encoding::encode_uint(self.fork, buffer)?;
        let rest = crate::encoding::encode_uint(self.ancestors, rest)?;
        let rest = crate::encoding::encode_uint(self.length, rest)?;
        self.signature.encode(rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (fork, rest) = crate::encoding::decode_uint(buffer)?;
        let (ancestors, rest) = crate::encoding::decode_uint(rest)?;
        let (length, rest) = crate::encoding::decode_uint(rest)?;
        let (signature, rest) = Box::<[u8]>::decode(rest)?;
        Ok((
            Self {
                fork,
                ancestors,
                length,
                signature,
            },
            rest,
        ))
    }
}

impl CompactEncoding for BitfieldUpdate {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(1 + crate::encoding::uint_encoded_size(self.start)?
            + crate::encoding::uint_encoded_size(self.length)?)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = write_array(&[u8::from(self.drop)], buffer)?;
        let rest = crate::encoding::encode_uint(self.start, rest)?;
        crate::encoding::encode_uint(self.length, rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let ([flags], rest) = take_array::<1>(buffer)?;
        let (start, rest) = crate::encoding::decode_uint(rest)?;
        let (length, rest) = crate::encoding::decode_uint(rest)?;
        let end = start
            .checked_add(length)
            .ok_or_else(|| EncodingError::invalid_data("bitfield range overflow"))?;
        let max_blocks = MAX_TREE_INDEX / 2 + 1;
        if end > max_blocks {
            return Err(EncodingError::invalid_data(
                "bitfield range exceeds Hypercore address space",
            ));
        }
        Ok((
            BitfieldUpdate {
                drop: flags & 1 != 0,
                start,
                length,
            },
            rest,
        ))
    }
}

/// Oplog entry, matching `messages.oplog.entry` in Hypercore JS.
#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) user_data: Option<KeyValue>,
    pub(crate) tree_nodes: Vec<Node>,
    pub(crate) tree_upgrade: Option<EntryTreeUpgrade>,
    pub(crate) bitfield: Option<BitfieldUpdate>,
}

impl CompactEncoding for Entry {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        let mut out = 1;
        if let Some(user_data) = &self.user_data {
            out += user_data.encoded_size()?;
        }
        if !self.tree_nodes.is_empty() {
            out += tree_nodes_size(&self.tree_nodes)?;
        }
        if let Some(tree_upgrade) = &self.tree_upgrade {
            out += tree_upgrade.encoded_size()?;
        }
        if let Some(bitfield) = &self.bitfield {
            out += bitfield.encoded_size()?;
        }
        Ok(out)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let (flag_buf, mut rest) = take_array_mut::<1>(buffer)?;
        let mut flags = 0u8;
        if let Some(user_data) = &self.user_data {
            flags |= 1;
            rest = user_data.encode(rest)?;
        }
        if !self.tree_nodes.is_empty() {
            flags |= 2;
            rest = encode_tree_nodes(&self.tree_nodes, rest)?;
        }
        if let Some(tree_upgrade) = &self.tree_upgrade {
            flags |= 4;
            rest = tree_upgrade.encode(rest)?;
        }
        if let Some(bitfield) = &self.bitfield {
            flags |= 8;
            rest = bitfield.encode(rest)?;
        }
        flag_buf[0] = flags;
        Ok(rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let ([flags], rest) = take_array::<1>(buffer)?;
        let (user_data, rest) = if flags & 1 != 0 {
            let (x, rest) = KeyValue::decode(rest)?;
            (Some(x), rest)
        } else {
            (None, rest)
        };
        let (tree_nodes, rest) = if flags & 2 != 0 {
            decode_tree_nodes(rest)?
        } else {
            (vec![], rest)
        };
        let (tree_upgrade, rest) = if flags & 4 != 0 {
            let (x, rest) = EntryTreeUpgrade::decode(rest)?;
            (Some(x), rest)
        } else {
            (None, rest)
        };
        let (bitfield, rest) = if flags & 8 != 0 {
            let (x, rest) = BitfieldUpdate::decode(rest)?;
            (Some(x), rest)
        } else {
            (None, rest)
        };
        Ok((
            Self {
                user_data,
                tree_nodes,
                tree_upgrade,
                bitfield,
            },
            rest,
        ))
    }
}
