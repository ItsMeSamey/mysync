//! Prefix-scoped Hyperbee view.

use derive_builder::Builder;
use futures::{Stream, StreamExt};
use hypercore::replication::{ReadOptions, UpdateOptions};
use peeroxide::SwarmConnection;

use crate::{
    keys::InfiniteKeys::Positive,
    traverse::{
        KeyDataStream,
        LimitValue::{Finite, Infinite},
        TraverseConfig,
    },
    Batch, ClearOptions, DiffEntry, HistoryEntry, HistoryOptions, Hyperbee, HyperbeeError,
    HyperbeeHeader, KeyValueData, ReplicationTask, Shared, Tree, WatchEvent, WatchOptions,
};

pub static DEFAULT_PREFIXED_SEPERATOR: &[u8; 1] = b"\0";

#[derive(Builder, Debug, Clone)]
#[builder(derive(Debug))]
pub struct PrefixedConfig {
    #[builder(default = "DEFAULT_PREFIXED_SEPERATOR.to_vec()")]
    /// Separator between the namespace prefix and key.
    pub seperator: Vec<u8>,
}

impl Default for PrefixedConfig {
    fn default() -> Self {
        Self {
            seperator: DEFAULT_PREFIXED_SEPERATOR.to_vec(),
        }
    }
}

/// Hyperbee-compatible sub-database view.
#[derive(Debug, Clone)]
pub struct Prefixed {
    /// Namespace prefix, excluding this view's separator.
    pub prefix: Vec<u8>,
    tree: Shared<Tree>,
    conf: PrefixedConfig,
    namespace: Vec<u8>,
}

/// Atomic batch scoped to a [`Prefixed`] namespace.
#[derive(Debug)]
pub struct PrefixedBatch {
    inner: Batch,
    namespace: Vec<u8>,
}

impl Prefixed {
    pub(crate) fn new(prefix: &[u8], tree: Shared<Tree>, conf: PrefixedConfig) -> Self {
        let mut namespace = Vec::with_capacity(prefix.len() + conf.seperator.len());
        namespace.extend_from_slice(prefix);
        namespace.extend_from_slice(&conf.seperator);
        Self {
            prefix: prefix.to_vec(),
            tree,
            conf,
            namespace,
        }
    }

    #[inline]
    fn base(&self) -> Hyperbee {
        Hyperbee {
            tree: self.tree.clone(),
        }
    }

    #[inline]
    fn prefixed_key(&self, key: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.namespace.len() + key.len());
        out.extend_from_slice(&self.namespace);
        out.extend_from_slice(key);
        out
    }

    #[inline]
    fn decode_entry(&self, mut entry: KeyValueData) -> KeyValueData {
        strip_entry_prefix(&mut entry, self.namespace.len());
        entry
    }

    fn bounded_config(&self, conf: &TraverseConfig) -> TraverseConfig {
        let (min_value, min_inclusive) = match &conf.min_value {
            Infinite(_) => (Finite(self.namespace.clone()), false),
            Finite(key) => (Finite(self.prefixed_key(key)), conf.min_inclusive),
        };
        let (max_value, max_inclusive) = match &conf.max_value {
            Infinite(_) => (
                increment_bytes(&self.namespace).map_or(Infinite(Positive), Finite),
                false,
            ),
            Finite(key) => (Finite(self.prefixed_key(key)), conf.max_inclusive),
        };
        TraverseConfig {
            min_value,
            min_inclusive,
            max_value,
            max_inclusive,
            reversed: conf.reversed,
            limit: conf.limit,
        }
    }

    /// Current global Hyperbee version.
    pub async fn version(&self) -> Result<u64, HyperbeeError> {
        self.tree.read().await.version().await
    }

    /// Get one namespace-local entry.
    pub async fn get(&self, key: &[u8]) -> Result<Option<(u64, Option<Vec<u8>>)>, HyperbeeError> {
        self.tree.read().await.get(&self.prefixed_key(key)).await
    }

    /// Get one namespace-local entry with its key and sequence number.
    pub async fn get_entry(&self, key: &[u8]) -> Result<Option<KeyValueData>, HyperbeeError> {
        Ok(self
            .base()
            .get_entry(&self.prefixed_key(key))
            .await?
            .map(|entry| self.decode_entry(entry)))
    }

    /// Decode a mutation block by global Hypercore sequence number.
    pub async fn get_by_seq(&self, seq: u64) -> Result<Option<KeyValueData>, HyperbeeError> {
        self.get_by_seq_with_options(seq, ReadOptions::default())
            .await
    }

    /// Decode a mutation block with Hypercore read controls.
    pub async fn get_by_seq_with_options(
        &self,
        seq: u64,
        options: ReadOptions,
    ) -> Result<Option<KeyValueData>, HyperbeeError> {
        Ok(self
            .base()
            .get_by_seq_with_options(seq, options)
            .await?
            .map(|entry| self.decode_entry(entry)))
    }

    /// Insert a namespace-local key/value pair.
    pub async fn put(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<(Option<u64>, u64), HyperbeeError> {
        let key = self.prefixed_key(key);
        let write_lock = self.tree.read().await.write_lock.clone();
        let _guard = write_lock.lock().await;
        self.tree.read().await.put(&key, value).await
    }

    /// Compare-and-swap a namespace-local key.
    pub async fn put_compare_and_swap(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        cas: impl FnOnce(Option<&KeyValueData>, &KeyValueData) -> bool,
    ) -> Result<(Option<u64>, Option<u64>), HyperbeeError> {
        let key = self.prefixed_key(key);
        let prefix_len = self.namespace.len();
        let write_lock = self.tree.read().await.write_lock.clone();
        let _guard = write_lock.lock().await;
        self.tree
            .read()
            .await
            .put_compare_and_swap(&key, value, move |old, new| {
                let old = old.cloned().map(|mut entry| {
                    strip_entry_prefix(&mut entry, prefix_len);
                    entry
                });
                let mut new = new.clone();
                strip_entry_prefix(&mut new, prefix_len);
                cas(old.as_ref(), &new)
            })
            .await
    }

    /// Delete a namespace-local key.
    pub async fn del(&self, key: &[u8]) -> Result<Option<u64>, HyperbeeError> {
        let key = self.prefixed_key(key);
        let write_lock = self.tree.read().await.write_lock.clone();
        let _guard = write_lock.lock().await;
        self.tree.read().await.del(&key).await
    }

    /// Compare-and-swap delete a namespace-local key.
    pub async fn del_compare_and_swap(
        &self,
        key: &[u8],
        cas: impl FnOnce(&KeyValueData) -> bool,
    ) -> Result<Option<(bool, u64)>, HyperbeeError> {
        let key = self.prefixed_key(key);
        let prefix_len = self.namespace.len();
        let write_lock = self.tree.read().await.write_lock.clone();
        let _guard = write_lock.lock().await;
        self.tree
            .read()
            .await
            .del_compare_and_swap(&key, move |entry| {
                let mut entry = entry.clone();
                strip_entry_prefix(&mut entry, prefix_len);
                cas(&entry)
            })
            .await
    }

    /// Traverse only this namespace and strip the namespace prefix from yielded keys.
    pub async fn traverse(&self, conf: &TraverseConfig) -> Result<KeyDataStream, HyperbeeError> {
        let stream = self
            .tree
            .read()
            .await
            .traverse(self.bounded_config(conf))
            .await?;
        let prefix_len = self.namespace.len();
        Ok(Box::pin(stream.map(move |result| {
            result.map(|mut entry| {
                strip_entry_prefix(&mut entry, prefix_len);
                entry
            })
        })))
    }

    /// Hyperbee-compatible name for namespace-local sorted traversal.
    pub async fn create_read_stream(
        &self,
        conf: TraverseConfig,
    ) -> Result<KeyDataStream, HyperbeeError> {
        self.traverse(&conf).await
    }

    /// Return the first namespace-local entry in a sorted range.
    pub async fn peek(
        &self,
        mut conf: TraverseConfig,
    ) -> Result<Option<KeyValueData>, HyperbeeError> {
        conf.limit = Some(1);
        self.traverse(&conf).await?.next().await.transpose()
    }

    /// Start an atomic namespace-local batch.
    pub async fn batch(&self) -> Result<PrefixedBatch, HyperbeeError> {
        Ok(PrefixedBatch {
            inner: self.base().batch().await?,
            namespace: self.namespace.clone(),
        })
    }

    /// Return mutation history using the same prefix-decoding behavior as Hyperbee JS.
    pub async fn create_history_stream(
        &self,
        options: HistoryOptions,
    ) -> Result<impl Stream<Item = Result<HistoryEntry, HyperbeeError>> + use<>, HyperbeeError>
    {
        let stream = self.base().create_history_stream(options).await?;
        let prefix_len = self.namespace.len();
        Ok(stream.map(move |result| {
            result.map(|mut history| {
                strip_entry_prefix(&mut history.entry, prefix_len);
                history
            })
        }))
    }

    /// Compute namespace-local shallow changes against another global version.
    pub async fn create_diff_stream(
        &self,
        other_version: u64,
        conf: TraverseConfig,
    ) -> Result<impl Stream<Item = Result<DiffEntry, HyperbeeError>> + use<>, HyperbeeError> {
        let stream = self
            .base()
            .create_diff_stream(other_version, self.bounded_config(&conf))
            .await?;
        let prefix_len = self.namespace.len();
        Ok(stream.map(move |result| {
            result.map(|mut diff| {
                strip_diff_prefix(&mut diff, prefix_len);
                diff
            })
        }))
    }

    /// Compute namespace-local shallow changes against another prefixed view.
    pub async fn create_diff_stream_with(
        &self,
        other: &Prefixed,
        conf: TraverseConfig,
    ) -> Result<impl Stream<Item = Result<DiffEntry, HyperbeeError>> + use<>, HyperbeeError> {
        let stream = self
            .base()
            .create_diff_stream_with(&other.base(), self.bounded_config(&conf))
            .await?;
        let prefix_len = self.namespace.len();
        Ok(stream.map(move |result| {
            result.map(|mut diff| {
                strip_diff_prefix(&mut diff, prefix_len);
                diff
            })
        }))
    }

    /// Create a read-only namespace view at a Hyperbee version.
    pub async fn checkout(&self, version: u64) -> Result<Self, HyperbeeError> {
        let bee = self.base().checkout(version).await?;
        Ok(Self::new(&self.prefix, bee.tree, self.conf.clone()))
    }

    /// Snapshot this namespace at its current global Hyperbee version.
    pub async fn snapshot(&self) -> Result<Self, HyperbeeError> {
        self.checkout(self.version().await?).await
    }

    /// Return and decode the shared Hyperbee header.
    pub async fn get_header(&self) -> Result<Option<HyperbeeHeader>, HyperbeeError> {
        self.base().get_header().await
    }

    /// Return and decode the shared Hyperbee header with Hypercore read controls.
    pub async fn get_header_with_options(
        &self,
        options: ReadOptions,
    ) -> Result<Option<HyperbeeHeader>, HyperbeeError> {
        self.base().get_header_with_options(options).await
    }

    pub async fn id(&self) -> String {
        self.base().id().await
    }

    pub async fn key(&self) -> Result<[u8; 32], HyperbeeError> {
        self.base().key().await
    }

    pub async fn discovery_key(&self) -> Result<[u8; 32], HyperbeeError> {
        self.base().discovery_key().await
    }

    pub async fn writable(&self) -> bool {
        self.base().writable().await
    }

    pub async fn readable(&self) -> bool {
        self.base().readable().await
    }

    pub async fn update(&self) -> Result<bool, HyperbeeError> {
        self.base().update().await
    }

    pub async fn update_with_options(&self, options: UpdateOptions) -> Result<bool, HyperbeeError> {
        self.base().update_with_options(options).await
    }

    pub async fn with_read_options(&self, options: ReadOptions) -> Result<Self, HyperbeeError> {
        let bee = self.base().with_read_options(options).await?;
        Ok(Self::new(&self.prefix, bee.tree, self.conf.clone()))
    }

    /// Clear unlinked blocks on the shared tree, matching Hyperbee's view behavior.
    pub async fn clear_unlinked(&self, options: ClearOptions) -> Result<u64, HyperbeeError> {
        self.base().clear_unlinked(options).await
    }

    /// Release decoded read-cache entries retained by this shared tree.
    pub async fn clear_read_cache(&self) {
        self.base().clear_read_cache().await;
    }

    /// Sub-database views cannot own watchers in Hyperbee JS.
    pub fn watch(&self) -> impl Stream<Item = Result<WatchEvent, HyperbeeError>> + use<> {
        futures::stream::once(async {
            Err(HyperbeeError::InvalidArgument(
                "Can only watch the main bee instance".into(),
            ))
        })
    }

    /// Sub-database views cannot own watchers in Hyperbee JS.
    pub fn watch_with_options(
        &self,
        _options: WatchOptions,
    ) -> impl Stream<Item = Result<WatchEvent, HyperbeeError>> + use<> {
        self.watch()
    }

    /// Sub-database views cannot own range watchers in Hyperbee JS.
    pub fn watch_range(
        &self,
        _range: TraverseConfig,
    ) -> impl Stream<Item = Result<WatchEvent, HyperbeeError>> + use<> {
        self.watch()
    }

    /// Sub-database views cannot own range watchers in Hyperbee JS.
    pub fn watch_range_with_options(
        &self,
        _range: TraverseConfig,
        _options: WatchOptions,
    ) -> impl Stream<Item = Result<WatchEvent, HyperbeeError>> + use<> {
        self.watch()
    }

    pub async fn get_and_watch(&self, _key: &[u8]) -> Result<crate::EntryWatcher, HyperbeeError> {
        Err(HyperbeeError::InvalidArgument(
            "Can only watch the main bee instance".into(),
        ))
    }

    /// Replicate the shared Hypercore over an established Peeroxide connection.
    pub async fn replicate(
        &self,
        connection: SwarmConnection,
    ) -> Result<ReplicationTask, HyperbeeError> {
        self.base().replicate(connection).await
    }

    /// Close the underlying Hypercore session, matching Hyperbee sub-view ownership.
    pub async fn close(&self) -> Result<(), HyperbeeError> {
        self.base().close().await
    }

    /// Create a nested sub-database.
    pub fn sub(&self, prefix: &[u8], config: PrefixedConfig) -> Self {
        let mut nested = Vec::with_capacity(self.namespace.len() + prefix.len());
        nested.extend_from_slice(&self.namespace);
        nested.extend_from_slice(prefix);
        Self::new(&nested, self.tree.clone(), config)
    }
}

impl PrefixedBatch {
    #[inline]
    fn prefixed_key(&self, key: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.namespace.len() + key.len());
        out.extend_from_slice(&self.namespace);
        out.extend_from_slice(key);
        out
    }

    #[inline]
    fn decode_entry(&self, mut entry: KeyValueData) -> KeyValueData {
        strip_entry_prefix(&mut entry, self.namespace.len());
        entry
    }

    fn bounded_config(&self, conf: &TraverseConfig) -> TraverseConfig {
        let (min_value, min_inclusive) = match &conf.min_value {
            Infinite(_) => (Finite(self.namespace.clone()), false),
            Finite(key) => (Finite(self.prefixed_key(key)), conf.min_inclusive),
        };
        let (max_value, max_inclusive) = match &conf.max_value {
            Infinite(_) => (
                increment_bytes(&self.namespace).map_or(Infinite(Positive), Finite),
                false,
            ),
            Finite(key) => (Finite(self.prefixed_key(key)), conf.max_inclusive),
        };
        TraverseConfig {
            min_value,
            min_inclusive,
            max_value,
            max_inclusive,
            reversed: conf.reversed,
            limit: conf.limit,
        }
    }

    pub async fn get(&self, key: &[u8]) -> Result<Option<KeyValueData>, HyperbeeError> {
        Ok(self
            .inner
            .get(&self.prefixed_key(key))
            .await?
            .map(|entry| self.decode_entry(entry)))
    }

    pub async fn put(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<(Option<u64>, u64), HyperbeeError> {
        self.inner.put(&self.prefixed_key(key), value).await
    }

    pub async fn del(&self, key: &[u8]) -> Result<Option<u64>, HyperbeeError> {
        self.inner.del(&self.prefixed_key(key)).await
    }

    pub async fn get_by_seq(&self, seq: u64) -> Result<Option<KeyValueData>, HyperbeeError> {
        Ok(self
            .inner
            .get_by_seq(seq)
            .await?
            .map(|entry| self.decode_entry(entry)))
    }

    pub async fn peek(&self, conf: TraverseConfig) -> Result<Option<KeyValueData>, HyperbeeError> {
        Ok(self
            .inner
            .peek(self.bounded_config(&conf))
            .await?
            .map(|entry| self.decode_entry(entry)))
    }

    pub async fn create_read_stream(
        &self,
        conf: TraverseConfig,
    ) -> Result<KeyDataStream, HyperbeeError> {
        let stream = self
            .inner
            .create_read_stream(self.bounded_config(&conf))
            .await?;
        let prefix_len = self.namespace.len();
        Ok(Box::pin(stream.map(move |result| {
            result.map(|mut entry| {
                strip_entry_prefix(&mut entry, prefix_len);
                entry
            })
        })))
    }

    pub async fn put_compare_and_swap(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        cas: impl FnOnce(Option<&KeyValueData>, &KeyValueData) -> bool,
    ) -> Result<(Option<u64>, Option<u64>), HyperbeeError> {
        let prefix_len = self.namespace.len();
        self.inner
            .put_compare_and_swap(&self.prefixed_key(key), value, move |old, new| {
                let old = old.cloned().map(|mut entry| {
                    strip_entry_prefix(&mut entry, prefix_len);
                    entry
                });
                let mut new = new.clone();
                strip_entry_prefix(&mut new, prefix_len);
                cas(old.as_ref(), &new)
            })
            .await
    }

    pub async fn del_compare_and_swap(
        &self,
        key: &[u8],
        cas: impl FnOnce(&KeyValueData) -> bool,
    ) -> Result<Option<(bool, u64)>, HyperbeeError> {
        let prefix_len = self.namespace.len();
        self.inner
            .del_compare_and_swap(&self.prefixed_key(key), move |entry| {
                let mut entry = entry.clone();
                strip_entry_prefix(&mut entry, prefix_len);
                cas(&entry)
            })
            .await
    }

    pub async fn flush(&self) -> Result<(), HyperbeeError> {
        self.inner.flush().await
    }

    pub async fn close(&self) -> Result<(), HyperbeeError> {
        self.inner.close().await
    }
}

#[inline]
fn strip_entry_prefix(entry: &mut KeyValueData, prefix_len: usize) {
    if prefix_len >= entry.key.len() {
        entry.key.clear();
    } else {
        entry.key.drain(..prefix_len);
    }
}

#[inline]
fn strip_diff_prefix(diff: &mut DiffEntry, prefix_len: usize) {
    if let Some(entry) = diff.left.as_mut() {
        strip_entry_prefix(entry, prefix_len);
    }
    if let Some(entry) = diff.right.as_mut() {
        strip_entry_prefix(entry, prefix_len);
    }
}

fn increment_bytes(pref: &[u8]) -> Option<Vec<u8>> {
    if pref.is_empty() {
        return Some(vec![0]);
    }
    let mut out = pref.to_vec();
    for index in (0..out.len()).rev() {
        if out[index] != u8::MAX {
            out[index] += 1;
            out.truncate(index + 1);
            return Some(out);
        }
    }
    None
}

#[cfg(test)]
mod test {
    use super::{
        increment_bytes, Finite, PrefixedConfig, PrefixedConfigBuilder, DEFAULT_PREFIXED_SEPERATOR,
    };
    use crate::{
        traverse::{KeyDataResult, TraverseConfig, TraverseConfigBuilder},
        Hyperbee,
    };

    #[test]
    fn prefixed_conf() -> Result<(), Box<dyn std::error::Error>> {
        let p = PrefixedConfigBuilder::default().build()?;
        assert_eq!(p.seperator, b"\0");
        let p = PrefixedConfig::default();
        assert_eq!(p.seperator, b"\0");
        Ok(())
    }

    #[tokio::test]
    async fn test_increment_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let orig: Vec<u8> = "foo".into();
        let res = increment_bytes(&orig);
        assert_eq!(res, Some(vec![102, 111, 112]));

        let orig: Vec<u8> = vec![];
        let res = increment_bytes(&orig);
        assert_eq!(res, Some(vec![0]));

        let orig: Vec<u8> = vec![1, 2, u8::MAX];
        let res = increment_bytes(&orig);
        assert_eq!(res, Some(vec![1, 3]));

        let orig = vec![u8::MAX, u8::MAX];
        assert_eq!(increment_bytes(&orig), None);
        Ok(())
    }

    #[tokio::test]
    async fn prefix() -> Result<(), Box<dyn std::error::Error>> {
        let hb = Hyperbee::from_ram().await?;

        let prefix = b"my_prefix";
        let key = b"hello";

        let prefixed_hb = hb.sub(prefix, Default::default());

        hb.put(key, Some(b"no prefix")).await?;

        prefixed_hb.put(key, Some(b"with prefix")).await?;

        // regular no prefix
        let Some((_, Some(res))) = hb.get(key).await? else {
            panic!("could not get key")
        };
        assert_eq!(res, b"no prefix");
        // with prefix
        let Some((_, Some(res))) = prefixed_hb.get(key).await? else {
            panic!("could not get key")
        };
        assert_eq!(res, b"with prefix");
        // regular no prefix
        // with prefix
        let manually_prefixed_key = [
            prefix.to_vec(),
            DEFAULT_PREFIXED_SEPERATOR.to_vec(),
            key.to_vec(),
        ]
        .concat();

        // with prefix from regular
        let Some((_, Some(res))) = hb.get(&manually_prefixed_key).await? else {
            panic!("could not get key")
        };
        assert_eq!(res, b"with prefix");

        // reg delete does not delete prefixed
        assert!(hb.del(key).await?.is_some());
        // reg is gone
        assert!(hb.get(key).await?.is_none());
        // prefixed still there, accessible by reg hb
        assert!(hb.get(&manually_prefixed_key).await?.is_some());
        // prefixed hb still gets key
        assert!(prefixed_hb.get(key).await?.is_some());
        // prefixed hb delete works
        assert!(prefixed_hb.del(key).await?.is_some());
        // it's gone now
        assert!(prefixed_hb.get(key).await?.is_none());
        Ok(())
    }

    use futures::Stream;
    use futures::StreamExt;
    #[tokio::test]
    async fn prefixed_traverse_basic() -> Result<(), Box<dyn std::error::Error>> {
        let hb = Hyperbee::from_ram().await?;

        let prefix = b"p:";

        let prefixed_hb = hb.sub(prefix, Default::default());

        hb.put(b"a", None).await?;
        hb.put(b"b", None).await?;

        prefixed_hb.put(b"c", None).await?;
        prefixed_hb.put(b"a", None).await?;
        prefixed_hb.put(b"b", None).await?;
        prefixed_hb.put(b"e", None).await?;
        prefixed_hb.put(b"f", None).await?;

        hb.put(b"d", None).await?;
        hb.put(b"e", None).await?;
        // prefix + 1
        hb.put(
            &increment_bytes(prefix).expect("test prefix has a finite successor"),
            None,
        )
        .await?;

        let mut expected: Vec<Vec<u8>> = vec![b"a", b"b", b"c", b"e", b"f"]
            .into_iter()
            .map(|x| x.to_vec())
            .collect();

        async fn collect(x: impl Stream<Item = KeyDataResult>) -> Vec<Vec<u8>> {
            x.collect::<Vec<KeyDataResult>>()
                .await
                .into_iter()
                .map(|x| x.unwrap().key)
                .collect()
        }

        let stream = prefixed_hb.traverse(&TraverseConfig::default()).await?;
        let res = collect(stream).await;
        assert_eq!(res, expected);

        // with lower bound
        let conf = TraverseConfigBuilder::default()
            .min_value(Finite(b"b".into()))
            .build()?;
        let stream = prefixed_hb.traverse(&conf).await?;
        let res = collect(stream).await;
        assert_eq!(res, expected[1..]);

        // with lower bound exclusive
        let conf = TraverseConfigBuilder::default()
            .min_value(Finite(b"a".into()))
            .min_inclusive(false)
            .build()?;
        let stream = prefixed_hb.traverse(&conf).await?;
        let res = collect(stream).await;
        assert_eq!(res, expected[1..]);

        // with upper bound
        let conf = TraverseConfigBuilder::default()
            .max_value(Finite(b"e".into()))
            .build()?;
        let stream = prefixed_hb.traverse(&conf).await?;
        let res = collect(stream).await;
        assert_eq!(res, expected[..4]);

        // exclusive upper bound
        let conf = TraverseConfigBuilder::default()
            .max_value(Finite(b"f".into()))
            .max_inclusive(false)
            .build()?;
        let stream = prefixed_hb.traverse(&conf).await?;
        let res = collect(stream).await;
        assert_eq!(res, expected[..4]);

        expected.reverse();
        // reversed
        let conf = TraverseConfigBuilder::default().reversed(true).build()?;
        let stream = prefixed_hb.traverse(&conf).await?;
        let res = collect(stream).await;
        assert_eq!(res, expected);

        // with lower bound
        let conf = TraverseConfigBuilder::default()
            .reversed(true)
            .min_value(Finite(b"b".into()))
            .build()?;
        let stream = prefixed_hb.traverse(&conf).await?;
        let res = collect(stream).await;
        assert_eq!(res, expected[..4]);

        // with lower bound exclusive
        let conf = TraverseConfigBuilder::default()
            .reversed(true)
            .min_value(Finite(b"a".into()))
            .min_inclusive(false)
            .build()?;
        let stream = prefixed_hb.traverse(&conf).await?;
        let res = collect(stream).await;
        assert_eq!(res, expected[..4]);

        // with upper bound
        let conf = TraverseConfigBuilder::default()
            .reversed(true)
            .max_value(Finite(b"e".into()))
            .build()?;
        let stream = prefixed_hb.traverse(&conf).await?;
        let res = collect(stream).await;
        assert_eq!(res, expected[1..]);

        // exclusive upper bound
        let conf = TraverseConfigBuilder::default()
            .reversed(true)
            .max_value(Finite(b"f".into()))
            .max_inclusive(false)
            .build()?;
        let stream = prefixed_hb.traverse(&conf).await?;
        let res = collect(stream).await;
        assert_eq!(res, expected[1..]);
        Ok(())
    }
}
