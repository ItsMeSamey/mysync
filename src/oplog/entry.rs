use compact_encoding::{
    CompactEncoding, EncodingError, map_decode, map_encode, sum_encoded_size, take_array,
    take_array_mut, write_array,
};

use crate::common::BitfieldUpdate;
use hypercore_schema::Node;
use super::header::KeyValue;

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
        Ok(sum_encoded_size!(self.fork, self.ancestors, self.length, self.signature))
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        Ok(map_encode!(buffer, self.fork, self.ancestors, self.length, self.signature))
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let ((fork, ancestors, length, signature), rest) =
            map_decode!(buffer, [u64, u64, u64, Box<[u8]>]);
        Ok((Self { fork, ancestors, length, signature }, rest))
    }
}

impl CompactEncoding for BitfieldUpdate {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(1 + sum_encoded_size!(self.start, self.length))
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = write_array(&[u8::from(self.drop)], buffer)?;
        Ok(map_encode!(rest, self.start, self.length))
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let ([flags], rest) = take_array::<1>(buffer)?;
        let ((start, length), rest) = map_decode!(rest, [u64, u64]);
        Ok((BitfieldUpdate { drop: flags & 1 != 0, start, length }, rest))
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
        if let Some(user_data) = &self.user_data { out += user_data.encoded_size()?; }
        if !self.tree_nodes.is_empty() { out += self.tree_nodes.encoded_size()?; }
        if let Some(tree_upgrade) = &self.tree_upgrade { out += tree_upgrade.encoded_size()?; }
        if let Some(bitfield) = &self.bitfield { out += bitfield.encoded_size()?; }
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
            rest = self.tree_nodes.encode(rest)?;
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
        } else { (None, rest) };
        let (tree_nodes, rest) = if flags & 2 != 0 {
            Vec::<Node>::decode(rest)?
        } else { (vec![], rest) };
        let (tree_upgrade, rest) = if flags & 4 != 0 {
            let (x, rest) = EntryTreeUpgrade::decode(rest)?;
            (Some(x), rest)
        } else { (None, rest) };
        let (bitfield, rest) = if flags & 8 != 0 {
            let (x, rest) = BitfieldUpdate::decode(rest)?;
            (Some(x), rest)
        } else { (None, rest) };
        Ok((Self { user_data, tree_nodes, tree_upgrade, bitfield }, rest))
    }
}
