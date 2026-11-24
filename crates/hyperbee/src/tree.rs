use derive_builder::Builder;
use futures::{stream, StreamExt};
#[cfg(feature = "corestore")]
use hypercore::CorestoreHandle;
use hypercore::{replication::SharedCore, AppendOutcome, HypercoreBuilder, Storage};
use prost::Message;

use crate::{
    blocks::{Blocks, BlocksBuilder},
    error::HyperbeeError,
    messages::{header::Metadata, Header},
    nearest_node,
    traverse::{KeyDataStream, Traverse, TraverseConfig},
    Node, Shared, PROTOCOL,
};
use std::{
    fmt::Debug,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, RwLock};

/// A key/value store built on [`hypercore::Hypercore`]. It uses an append only
/// [B-Tree](https://en.wikipedia.org/wiki/B-tree) and is compatible with the [JavaScript Hyperbee
/// library](https://docs.pears.com/building-blocks/hyperbee).
#[derive(Debug, Builder)]
#[builder(pattern = "owned", derive(Debug))]
pub struct Tree {
    pub blocks: Shared<Blocks>,
    #[builder(default = "Arc::new(Mutex::new(()))")]
    pub(crate) write_lock: Arc<Mutex<()>>,
    #[builder(default)]
    pub(crate) checkout: Option<u64>,
    /// Whether this tree owns the Hypercore session stored in `blocks` and should close it.
    #[builder(default = "true")]
    pub(crate) owns_core_session: bool,
}

impl Tree {
    /// The number of blocks in the hypercore.
    /// The first block is always the header block so:
    /// `version` would be the `seq` of the next block
    /// `version - 1` is most recent block
    pub async fn version(&self) -> Result<u64, HyperbeeError> {
        Ok(match self.checkout {
            Some(version) => version.max(1),
            None => self.blocks.read().await.info().await?.length.max(1),
        })
    }
    /// Gets the root of the tree.
    /// When `ensure_header == true` write the hyperbee header onto the hypercore if it does not exist.
    pub(crate) async fn get_root(
        &self,
        ensure_header: bool,
    ) -> Result<Option<Shared<Node>>, HyperbeeError> {
        let blocks = self.blocks.read().await;
        let core_length = blocks.info().await?.length;
        let version = self.checkout.unwrap_or(core_length).max(1);
        if version <= 1 {
            if core_length == 0 && ensure_header && self.checkout.is_none() {
                self.ensure_header().await?;
            }
            return Ok(None);
        }
        let root = blocks
            .get(&(version - 1), self.blocks.clone())
            .await?
            .read()
            .await
            .get_tree_node(0)?;
        Ok(Some(root))
    }

    #[cfg(feature = "debug")]
    pub async fn height(&self) -> Result<usize, HyperbeeError> {
        let Some(root) = self.get_root(false).await? else {
            // When there is no root, return zero.
            // TODO Should we also return zero when there is a root, but it is empty?
            // We currently return `1`.
            return Ok(0);
        };

        let root = root.read().await;
        root.height().await
    }

    /// Get the value corresponding to the provided `key` from the Hyperbee
    /// # Errors
    /// When `Hyperbee.get_root` fails
    pub async fn get(&self, key: &[u8]) -> Result<Option<(u64, Option<Vec<u8>>)>, HyperbeeError> {
        let node = match self.get_root(false).await? {
            None => return Ok(None),
            Some(node) => node,
        };
        let (matched, path) = nearest_node(node, key).await?;
        if matched.is_some() {
            let (node, key_index) = path.last().ok_or_else(|| {
                HyperbeeError::CorruptTree(
                    "matched key was returned without a traversal node".to_string(),
                )
            })?;
            let kv = node.read().await.get_key_value(*key_index).await?;
            return Ok(Some((kv.seq, kv.value)));
        }
        Ok(None)
    }

    /// Ensure the tree has a header
    async fn ensure_header(&self) -> Result<bool, HyperbeeError> {
        match self.create_header(None).await {
            Ok(_) => Ok(true),
            Err(e) => match e {
                HyperbeeError::HeaderAlreadyExists => Ok(false),
                other_errors => Err(other_errors),
            },
        }
    }

    /// Create the header for the Hyperbee. This must be done before writing anything else to the
    /// tree.
    pub async fn create_header(
        &self,
        metadata: Option<Metadata>,
    ) -> Result<AppendOutcome, HyperbeeError> {
        if self.checkout.is_some() {
            return Err(HyperbeeError::ReadOnly);
        }
        if self.blocks.read().await.info().await?.length != 0 {
            return Err(HyperbeeError::HeaderAlreadyExists);
        }
        let header = Header {
            protocol: PROTOCOL.to_string(),
            metadata,
        };
        let mut buf = Vec::with_capacity(header.encoded_len());
        header
            .encode(&mut buf)
            .map_err(HyperbeeError::HeaderEncodingError)?;
        self.blocks.read().await.append(&buf).await
    }

    #[cfg(feature = "debug")]
    /// Returs a string representing the structure of the tree showing the keys in each node
    pub async fn print(&self) -> Result<String, HyperbeeError> {
        let Some(root) = self.get_root(false).await? else {
            return Ok(String::new());
        };
        let out = crate::traverse::print(root).await?;
        Ok(out)
    }

    /// Traverse the tree based on the given [`TraverseConfig`]
    pub async fn traverse(&self, conf: TraverseConfig) -> Result<KeyDataStream, HyperbeeError> {
        let limit = conf.limit.unwrap_or(usize::MAX);
        let Some(root) = self.get_root(false).await? else {
            return Ok(Box::pin(stream::empty()));
        };
        // Decoded nodes hold only a weak reference to their Blocks view so the
        // cache cannot keep an entire Tree alive. Keep that view alive for the
        // lifetime of the returned stream, including detached checkout/diff streams.
        let blocks = self.blocks.clone();
        let stream = Traverse::new(root, conf);
        Ok(Box::pin(
            stream
                .map(move |kv_and_node| {
                    let _keep_alive = &blocks;
                    kv_and_node.0
                })
                .take(limit),
        ))
    }

    pub async fn from_storage_dir<T: AsRef<Path>>(
        path_to_storage_dir: T,
    ) -> Result<Tree, HyperbeeError> {
        let p: PathBuf = path_to_storage_dir.as_ref().to_owned();
        #[cfg(feature = "corestore")]
        let storage =
            if p.join("CORESTORE").exists() || p.join("db").exists() || !p.join("oplog").exists() {
                let store = CorestoreHandle::open(&p)?;
                let discovery_key = store.default_discovery_key()?;
                Storage::new_corestore(&store, discovery_key).await?
            } else {
                Storage::new_disk(&p, false).await?
            };
        #[cfg(not(feature = "corestore"))]
        let storage = {
            // Do not create an empty legacy database beside an unsupported
            // Corestore database, even if legacy files already coexist there.
            for marker in ["CORESTORE", "db"] {
                if p.join(marker)
                    .try_exists()
                    .map_err(hypercore::HypercoreError::from)?
                {
                    return Err(HyperbeeError::InvalidArgument(
                        "opening a Corestore directory requires the corestore feature".into(),
                    ));
                }
            }
            Storage::new_disk(&p, false).await?
        };
        let hc = SharedCore::from_hypercore(HypercoreBuilder::new(storage).build().await?);
        let blocks = BlocksBuilder::default().core(hc).build()?;
        Self::from_blocks(blocks)
    }
    pub async fn from_ram() -> Result<Tree, HyperbeeError> {
        let hc = SharedCore::from_hypercore(
            HypercoreBuilder::new(Storage::new_memory().await?)
                .build()
                .await?,
        );
        let blocks = BlocksBuilder::default().core(hc).build()?;
        Self::from_blocks(blocks)
    }

    pub fn from_hypercore<T: Into<SharedCore>>(hypercore: T) -> Result<Self, HyperbeeError> {
        let blocks = BlocksBuilder::default().core(hypercore.into()).build()?;
        Self::from_blocks(blocks)
    }

    fn from_blocks(blocks: Blocks) -> Result<Self, HyperbeeError> {
        Ok(TreeBuilder::default()
            .blocks(Arc::new(RwLock::new(blocks)))
            .build()?)
    }
}

impl Clone for Tree {
    fn clone(&self) -> Self {
        Self {
            blocks: self.blocks.clone(),
            write_lock: self.write_lock.clone(),
            checkout: self.checkout,
            owns_core_session: self.owns_core_session,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[tokio::test]
    async fn from_hc() -> Result<(), HyperbeeError> {
        let hc = HypercoreBuilder::new(Storage::new_memory().await?)
            .build()
            .await?;
        let tree = Tree::from_hypercore(hc)?;
        assert_eq!((None, 1), tree.put(b"hello", Some(b"world")).await?);
        assert_eq!(
            tree.get(b"hello").await?,
            Some((1u64, Some(b"world".into())))
        );
        Ok(())
    }

    #[tokio::test]
    async fn decoded_block_cache_does_not_keep_tree_alive() -> Result<(), HyperbeeError> {
        let tree = Tree::from_ram().await?;
        tree.put(b"hello", Some(b"world")).await?;
        assert!(tree.get(b"hello").await?.is_some());
        let blocks = Arc::downgrade(&tree.blocks);

        drop(tree);

        assert!(blocks.upgrade().is_none());
        Ok(())
    }
    #[cfg(feature = "debug")]
    #[tokio::test]
    async fn height_zero() -> Result<(), HyperbeeError> {
        let tree = Tree::from_ram().await?;
        assert_eq!(tree.height().await?, 0);

        tree.put(b"foo", None).await?;
        assert_eq!(tree.height().await?, 1);
        tree.del(b"foo").await?;
        // one reason to remove this method from public API. Should the empty root node ad to the height? It does.
        assert_eq!(tree.height().await?, 1);
        Ok(())
    }
}
