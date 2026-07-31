use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Deterministic revision ordering for an eventually-consistent LWW map.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Revision {
    pub counter: u64,
    pub writer: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvOp {
    pub version: u16,
    pub key: String,
    pub value: Option<Vec<u8>>,
    pub revision: Revision,
}

impl KvOp {
    pub fn put(key: impl Into<String>, value: Vec<u8>, revision: Revision) -> Result<Self> {
        Self::new(key.into(), Some(value), revision)
    }

    pub fn delete(key: impl Into<String>, revision: Revision) -> Result<Self> {
        Self::new(key.into(), None, revision)
    }

    fn new(key: String, value: Option<Vec<u8>>, revision: Revision) -> Result<Self> {
        if key.is_empty() || key.len() > 4096 {
            return Err(Error::InvalidInput(
                "KV keys must contain between 1 and 4096 bytes".into(),
            ));
        }
        Ok(Self {
            version: crate::PROTOCOL_VERSION,
            key,
            value,
            revision,
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let op: Self = serde_json::from_slice(bytes)?;
        if op.version != crate::PROTOCOL_VERSION {
            return Err(Error::Protocol("unsupported KV operation version".into()));
        }
        if op.key.is_empty() || op.key.len() > 4096 {
            return Err(Error::Protocol("invalid KV key length".into()));
        }
        Ok(op)
    }
}

/// Materialized state rebuilt by replaying operations from one or more cores.
#[derive(Clone, Debug, Default)]
pub struct KvStore {
    values: BTreeMap<String, (Revision, Option<Vec<u8>>)>,
}

impl KvStore {
    pub fn apply(&mut self, op: KvOp) -> bool {
        match self.values.get(&op.key) {
            Some((revision, _)) if *revision >= op.revision => false,
            _ => {
                self.values.insert(op.key, (op.revision, op.value));
                true
            }
        }
    }

    pub fn merge<'a>(&mut self, operations: impl IntoIterator<Item = &'a KvOp>) -> usize {
        operations
            .into_iter()
            .filter(|op| self.apply((*op).clone()))
            .count()
    }

    pub fn get(&self, key: &str) -> Option<&[u8]> {
        self.values.get(key).and_then(|(_, value)| value.as_deref())
    }

    pub fn revision(&self, key: &str) -> Option<Revision> {
        self.values.get(key).map(|(revision, _)| *revision)
    }

    pub fn live_entries(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.values
            .iter()
            .filter_map(|(key, (_, value))| value.as_deref().map(|value| (key.as_str(), value)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rev(counter: u64, writer: u8) -> Revision {
        Revision {
            counter,
            writer: [writer; 32],
        }
    }

    #[test]
    fn merge_is_order_independent() {
        let a = KvOp::put("event", b"old".to_vec(), rev(1, 1)).unwrap();
        let b = KvOp::put("event", b"new".to_vec(), rev(2, 1)).unwrap();
        let mut left = KvStore::default();
        left.merge([&a, &b]);
        let mut right = KvStore::default();
        right.merge([&b, &a]);
        assert_eq!(left.get("event"), right.get("event"));
        assert_eq!(left.get("event"), Some(b"new".as_slice()));
    }

    #[test]
    fn writer_breaks_equal_counter_ties() {
        let mut store = KvStore::default();
        store.apply(KvOp::put("x", vec![1], rev(4, 1)).unwrap());
        store.apply(KvOp::put("x", vec![2], rev(4, 2)).unwrap());
        assert_eq!(store.get("x"), Some([2].as_slice()));
    }

    #[test]
    fn tombstone_prevents_older_resurrection() {
        let mut store = KvStore::default();
        store.apply(KvOp::delete("x", rev(5, 1)).unwrap());
        store.apply(KvOp::put("x", vec![1], rev(4, 1)).unwrap());
        assert_eq!(store.get("x"), None);
        assert_eq!(store.revision("x"), Some(rev(5, 1)));
    }

    #[test]
    fn json_wire_round_trip() {
        let op = KvOp::put("unicode/🗓", vec![0, 1, 255], rev(8, 9)).unwrap();
        assert_eq!(KvOp::decode(&op.encode().unwrap()).unwrap(), op);
    }
}
