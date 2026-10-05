use hypercore_schema::Node;

use super::MerkleTreeChangeset;

/// Additional hash proof required to locate the common ancestor of a remote fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReorgWant {
    pub(crate) nodes: u64,
    pub(crate) start: u64,
    pub(crate) end: u64,
}

/// Verified remote fork head plus the progressively discovered divergence point.
#[derive(Debug, Clone)]
pub(crate) struct ReorgBatch {
    pub(crate) changeset: MerkleTreeChangeset,
    pub(crate) diff: Option<Node>,
    pub(crate) want: Option<ReorgWant>,
}

impl ReorgBatch {
    pub(crate) fn finished(&self) -> bool {
        self.want.is_none()
    }

    pub(crate) fn update_diff_root(&mut self, diff: Node) {
        let Some(want) = self.want.as_mut() else {
            return;
        };
        let diff_index = diff.index;
        let left = flat_tree::left_span(diff_index);
        let right = flat_tree::right_span(diff_index);
        let start = left / 2;
        let end = self.changeset.original_tree_length.min(right / 2 + 1);
        let Some(length) = end.checked_sub(start) else {
            self.want = None;
            return;
        };

        self.changeset.ancestors = start;
        self.diff = Some(diff);

        if diff_index & 1 == 0 || want.start >= self.changeset.original_tree_length || length == 0 {
            self.want = None;
            return;
        }

        want.start = start;
        want.end = end;
        want.nodes = diff_index.trailing_ones() as u64;
    }
}
