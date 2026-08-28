use crate::{Child, SharedNode};

#[derive(Debug, Default)]
/// Structure to store in-progress changes to the [`Hyperbee`]
pub(crate) struct Changes {
    pub seq: u64,
    pub key: Vec<u8>,
    pub value: Option<Vec<u8>>,
    pub nodes: Vec<SharedNode>,
}

impl Changes {
    pub fn new(seq: u64, key: &[u8], value: Option<&[u8]>) -> Self {
        Self {
            seq,
            key: key.to_vec(),
            value: value.map(<[u8]>::to_vec),
            nodes: vec![],
        }
    }

    /// Add a node that's changed. Returns the's stored node's reference
    #[tracing::instrument(skip(self, node))]
    pub fn add_node(&mut self, node: SharedNode) -> Child {
        // `usize` is never wider than `u64` on Rust's supported targets.
        let offset = self.nodes.len() as u64;
        self.nodes.push(node.clone());
        Child::new(self.seq, offset)
    }
}
