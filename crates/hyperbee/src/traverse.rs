//! Implementation of the [`Stream`] trait for [`Hyperbee`](crate::Hyperbee). Which allows
//! iterating over data in key-order, between a range, or in reverse asynchronously.
use std::{
    fmt::Debug,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use derive_builder::Builder;
use futures::Stream;

pub use crate::keys::InfiniteKeys;
use crate::{get_index_of_key, HyperbeeError, KeyValueData, SharedNode};

type PinnedFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Value yielded from the [`Stream`] created by traverse methods
pub type KeyDataResult = Result<KeyValueData, HyperbeeError>;
/// Owned asynchronous stream of Hyperbee entries.
pub type KeyDataStream = Pin<Box<dyn Stream<Item = KeyDataResult> + Send>>;
/// Value yielded from the [`Stream`] created by [`Traverse`].
type TreeItem = (KeyDataResult, SharedNode);

// TODO rename BoundaryValue?
#[derive(Clone, Debug)]
pub enum LimitValue {
    Finite(Vec<u8>),
    Infinite(InfiniteKeys),
}
use InfiniteKeys::*;
use LimitValue::*;

impl From<usize> for LimitValue {
    fn from(value: usize) -> Self {
        Finite(value.to_string().into_bytes())
    }
}

impl PartialEq<[u8]> for LimitValue {
    fn eq(&self, other: &[u8]) -> bool {
        match &self {
            Finite(vec) => vec.eq(other),
            Infinite(inf) => inf.eq(other),
        }
    }
}

impl PartialOrd<[u8]> for LimitValue {
    fn partial_cmp(&self, other: &[u8]) -> Option<std::cmp::Ordering> {
        match &self {
            Finite(vec) => {
                let slice: &[u8] = vec.as_ref();
                slice.partial_cmp(other)
            }
            Infinite(inf) => inf.partial_cmp(other),
        }
    }
}

fn validate_traverse_config_builder(builder: &TraverseConfigBuilder) -> Result<(), String> {
    match (&builder.min_value, &builder.max_value) {
        (Some(min), Some(max)) => match (min, max) {
            (_, Infinite(Negative)) => return Err("Maximum value is negative infinity".to_string()),
            (Infinite(Positive), _) => return Err("Minimum value is positive infinity".to_string()),
            (Finite(min), Finite(max)) => {
                if max < min {
                    return Err(format!(
                        "Minimum value [{min:?}] is greater than max [{max:?}]"
                    ));
                }
                if min == max {
                    #[allow(clippy::match_like_matches_macro)]
                    if match (builder.min_inclusive, builder.max_inclusive) {
                        (Some(false), _) => true,
                        (_, Some(false)) => true,
                        _ => false,
                    } {
                        return Err(format!(
                        "Minimum and maximum are equal [{min:?}] but the bounds are not both both inclusive min_inclusive = [{:?}] max_inclusive = [{:?}]",
                        builder.min_inclusive,
                        builder.max_inclusive
                    ));
                    }
                    return Ok(());
                }
            }
            (min, max) => {
                return Err(format!(
                    "Min limit [{min:?}] is greater than max limit [{max:?}]!"
                ))
            }
        },
        (_, _) => return Ok(()),
    }
    Ok(())
}

#[derive(Builder, Debug, Clone)]
#[builder(derive(Debug), build_fn(validate = "validate_traverse_config_builder"))]
/// Configuration for traverse methods
pub struct TraverseConfig {
    #[builder(default = "LimitValue::Infinite(InfiniteKeys::Negative)")]
    /// lower bound for traversal
    pub min_value: LimitValue,
    #[builder(default = "true")]
    /// whether `min_value` is inclusive
    pub min_inclusive: bool,
    #[builder(default = "LimitValue::Infinite(InfiniteKeys::Positive)")]
    /// upper bound for traversal
    pub max_value: LimitValue,
    #[builder(default = "true")]
    /// whether `max_value` is inclusive
    pub max_inclusive: bool,
    #[builder(default = "false")]
    /// traverse in reverse
    pub reversed: bool,
    #[builder(default)]
    /// Maximum number of entries to yield. `None` means unlimited.
    pub limit: Option<usize>,
}

impl Default for TraverseConfig {
    fn default() -> Self {
        Self {
            min_value: Infinite(Negative),
            min_inclusive: true,
            max_value: Infinite(Positive),
            max_inclusive: true,
            reversed: false,
            limit: None,
        }
    }
}

/// This looks crazy but... An explanation will help.
/// We are creating the iterator over the children and keys that are in bounds (set by `conf`) for
/// this `node`. Recall that in the iterator, even values are nodes, and odd values are the keys
/// between the nodes. And for leaf nodes we just get an iterator over even numbers.
///
/// Our stratagey is to find the index (`start`) for the first item which we iterate over. Note
/// that for `conf.reverse == true` this would be the item bounded by `conf.max_value`.
/// Once we have this value, we just iterate in the correct direction, until the end of the node.
/// We don't care about the other bounding value here because that is handled within the Traverse
/// logic.
#[allow(clippy::collapsible_else_if)]
enum ChildKeyIndexIter {
    Forward(std::iter::StepBy<std::ops::Range<usize>>),
    Reverse(std::iter::Rev<std::iter::StepBy<std::ops::Range<usize>>>),
}

impl Iterator for ChildKeyIndexIter {
    type Item = usize;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Forward(iter) => iter.next(),
            Self::Reverse(iter) => iter.next(),
        }
    }
}

async fn make_child_key_index_iter(
    conf: Arc<TraverseConfig>,
    node: SharedNode,
    n_keys: usize,
    n_children: usize,
) -> Result<ChildKeyIndexIter, HyperbeeError> {
    let is_leaf = n_children == 0;
    if !is_leaf
        && n_children
            != n_keys.checked_add(1).ok_or_else(|| {
                HyperbeeError::CorruptTree(
                    "key count overflows while validating child count".into(),
                )
            })?
    {
        return Err(HyperbeeError::CorruptTree(format!(
            "internal node has {n_keys} keys but {n_children} children"
        )));
    }
    let step_by = if is_leaf { 2 } else { 1 };

    let (starting_key, inclusive) = if conf.reversed {
        (&conf.max_value, conf.max_inclusive)
    } else {
        (&conf.min_value, conf.min_inclusive)
    };

    let (matched, index) = get_index_of_key(node, starting_key).await?;
    let start = if matched.is_some() {
        let key_index = index
            .checked_mul(2)
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| {
                HyperbeeError::CorruptTree("traversal key index overflows usize".into())
            })?;
        if inclusive {
            key_index
        } else {
            // exclusive
            if !conf.reversed {
                key_index + step_by
            } else {
                // reversed
                if key_index == 1 && step_by == 2 {
                    // when reversed, and matched, and the max limit is exclusive
                    // and matched key is the lowest key and node is a leaf.
                    // Then we can't take any keys or children from this node
                    return Ok(ChildKeyIndexIter::Forward((0..0).step_by(1)));
                    // NB don't let clippy rustfmt rewrite this if/else it is easier to document
                    // this way
                } else {
                    key_index - step_by
                }
            }
        }
    } else {
        // not matched
        let child_index = index.checked_mul(2).ok_or_else(|| {
            HyperbeeError::CorruptTree("traversal child index overflows usize".into())
        })?;
        if !is_leaf {
            child_index
        } else {
            // is leaf
            if !conf.reversed {
                child_index + 1
            } else {
                if child_index == 0 {
                    0
                } else {
                    child_index - 1
                }
            }
        }
    };

    let (start, stop) = if !conf.reversed {
        (
            start,
            n_keys
                .checked_mul(2)
                .and_then(|value| value.checked_add(1))
                .ok_or_else(|| {
                    HyperbeeError::CorruptTree("traversal stop overflows usize".into())
                })?,
        )
    } else {
        if is_leaf {
            (
                1,
                start.checked_add(1).ok_or_else(|| {
                    HyperbeeError::CorruptTree("reverse traversal stop overflows usize".into())
                })?,
            )
        } else {
            (
                0,
                start.checked_add(1).ok_or_else(|| {
                    HyperbeeError::CorruptTree("reverse traversal stop overflows usize".into())
                })?,
            )
        }
    };

    let iter = (start..stop).step_by(step_by);

    if conf.reversed {
        Ok(ChildKeyIndexIter::Reverse(iter.rev()))
    } else {
        Ok(ChildKeyIndexIter::Forward(iter))
    }
}

impl TraverseConfig {
    fn in_bounds(&self, value: &[u8]) -> bool {
        match self.min_value.partial_cmp(value) {
            Some(std::cmp::Ordering::Greater) | None => false,
            Some(std::cmp::Ordering::Equal) => self.min_inclusive,
            Some(std::cmp::Ordering::Less) => match self.max_value.partial_cmp(value) {
                Some(std::cmp::Ordering::Greater) => true,
                Some(std::cmp::Ordering::Equal) => self.max_inclusive,
                Some(std::cmp::Ordering::Less) | None => false,
            },
        }
    }
}

// TODO add options for just yielding keys without value
/// Struct used for iterating over hyperbee with a Stream.
/// Each iteration yields the key it's value, and the "seq" for the value (the index of the value
/// in the hypercore).
pub(crate) struct Traverse<'a> {
    /// Configuration for the traversal
    config: Arc<TraverseConfig>,
    /// The current node
    root: SharedNode,
    /// Option holding (number_of_keys, number_of_children) for this node
    n_keys_and_children_fut: Option<PinnedFut<'a, (usize, usize)>>,
    n_keys_and_children: Option<(usize, usize)>,

    /// Iterator over this node's keys and children.
    /// For a yielded value `i`. Even `i`'s are for children, odd are for keys.
    /// The index to the current key/child within the keys/children is geven by `i >> 1`.
    /// Leaf nodes get an iterator that on yields odd values.
    #[allow(clippy::type_complexity)]
    iter_fut: Option<PinnedFut<'a, Result<ChildKeyIndexIter, HyperbeeError>>>,
    iter: Option<ChildKeyIndexIter>,

    /// Future holding the next key
    next_key: Option<PinnedFut<'a, KeyDataResult>>,
    /// Future holding the next child
    next_child: Option<PinnedFut<'a, Result<Traverse<'a>, HyperbeeError>>>,
    /// Another instance of [`Traverse`] from a child node.
    child_stream: Option<Pin<Box<Traverse<'a>>>>,
}

impl Traverse<'_> {
    /// Create [`Traverse`] struct and to traverse the provided `node` based on the provided
    /// [`TraverseConfig`]
    pub fn new(note: SharedNode, config: TraverseConfig) -> Self {
        Self::new_shared(note, Arc::new(config))
    }

    fn new_shared(note: SharedNode, config: Arc<TraverseConfig>) -> Self {
        Traverse {
            config,
            root: note,
            n_keys_and_children_fut: Option::None,
            n_keys_and_children: Option::None,
            iter_fut: Option::None,
            iter: Option::None,
            next_key: Option::None,
            next_child: Option::None,
            child_stream: Option::None,
        }
    }
}

/// Return the tuple (number_of_keys, number_of_children) for the given node
async fn get_n_keys_and_children(node: SharedNode) -> (usize, usize) {
    let node = node.read().await;
    (node.keys.len(), node.n_children().await)
}

async fn get_key_and_value(node: SharedNode, index: usize) -> KeyDataResult {
    node.read().await.get_key_value(index).await
}

#[tracing::instrument]
async fn get_child_stream<'a>(
    node: SharedNode,
    index: usize,
    config: Arc<TraverseConfig>,
) -> Result<Traverse<'a>, HyperbeeError> {
    let child = node.read().await.get_child(index).await?;
    Ok(Traverse::new_shared(child, config))
}

impl Stream for Traverse<'_> {
    type Item = TreeItem;

    #[tracing::instrument(skip(self, cx))]
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            // Await the next key/value if one is in flight.
            if let Some(key_fut) = &mut self.next_key {
                match key_fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(out) => {
                        self.next_key = None;
                        if let Ok(res) = &out {
                            if !self.config.in_bounds(&res.key) {
                                return Poll::Ready(None);
                            }
                        }
                        return Poll::Ready(Some((out, self.root.clone())));
                    }
                }
            }

            // Resolve the next child, then immediately start polling that child
            // in this same scheduler turn when it is already available.
            if let Some(child_fut) = &mut self.next_child {
                match child_fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(out) => {
                        self.next_child = None;
                        match out {
                            Ok(stream) => {
                                self.child_stream = Some(Box::pin(stream));
                                continue;
                            }
                            Err(e) => {
                                return Poll::Ready(Some((
                                    Err(HyperbeeError::GetChildInTraverseError(Box::new(e))),
                                    self.root.clone(),
                                )));
                            }
                        }
                    }
                }
            }

            if let Some(stream) = &mut self.child_stream {
                match stream.as_mut().poll_next(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(out)) => return Poll::Ready(Some(out)),
                    Poll::Ready(None) => {
                        self.child_stream = None;
                        continue;
                    }
                }
            }

            // Resolve the key/child counts once. Drop the completed boxed future
            // immediately instead of retaining it for the node's full lifetime.
            let (n_keys, n_children) = if let Some(counts) = self.n_keys_and_children {
                counts
            } else {
                if self.n_keys_and_children_fut.is_none() {
                    self.n_keys_and_children_fut =
                        Some(Box::pin(get_n_keys_and_children(self.root.clone())));
                }
                let Some(count_future) = self.n_keys_and_children_fut.as_mut() else {
                    return Poll::Ready(Some((
                        Err(HyperbeeError::CorruptTree(
                            "traversal lost its node-count future".to_string(),
                        )),
                        self.root.clone(),
                    )));
                };
                let poll = count_future.as_mut().poll(cx);
                match poll {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(counts) => {
                        self.n_keys_and_children_fut = None;
                        self.n_keys_and_children = Some(counts);
                        continue;
                    }
                }
            };

            if self.iter.is_none() {
                if self.iter_fut.is_none() {
                    self.iter_fut = Some(Box::pin(make_child_key_index_iter(
                        self.config.clone(),
                        self.root.clone(),
                        n_keys,
                        n_children,
                    )));
                }
                let Some(iter_future) = self.iter_fut.as_mut() else {
                    return Poll::Ready(Some((
                        Err(HyperbeeError::CorruptTree(
                            "traversal lost its iterator future".to_string(),
                        )),
                        self.root.clone(),
                    )));
                };
                let poll = iter_future.as_mut().poll(cx);
                match poll {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(iter)) => {
                        self.iter_fut = None;
                        self.iter = Some(iter);
                        continue;
                    }
                    Poll::Ready(Err(e)) => {
                        self.iter_fut = None;
                        return Poll::Ready(Some((
                            Err(HyperbeeError::BuildIteratorInTraverseError(Box::new(e))),
                            self.root.clone(),
                        )));
                    }
                }
            }

            let Some(iter) = &mut self.iter else {
                return Poll::Ready(Some((
                    Err(HyperbeeError::CorruptTree(
                        "traversal state lost its initialized iterator".to_string(),
                    )),
                    self.root.clone(),
                )));
            };
            let Some(index) = iter.next() else {
                return Poll::Ready(None);
            };

            if index % 2 == 0 {
                self.next_child = Some(Box::pin(get_child_stream(
                    self.root.clone(),
                    index >> 1,
                    self.config.clone(),
                )));
            } else {
                self.next_key = Some(Box::pin(get_key_and_value(self.root.clone(), index >> 1)));
            }
        }
    }
}

#[cfg(feature = "debug")]
static LEADER: &str = "\t";

#[cfg(feature = "debug")]
/// Print the keys of the provided node and it's descendents as a tree
pub(crate) async fn print(node: SharedNode) -> Result<String, HyperbeeError> {
    let starting_height = node.read().await.height().await?;
    let mut out = "".to_string();
    let stream = Traverse::new(node, TraverseConfig::default());
    tokio::pin!(stream);
    while let Some((key_data, node)) = stream.next().await {
        let h = node.read().await.height().await?;
        out += &LEADER.repeat(starting_height - h);
        let k = key_data?.key;
        let decoded_k = String::from_utf8(k)?;
        out += &decoded_k;
        out += "\n";
    }
    Ok(out)
}

#[cfg(test)]
mod test {
    use futures::StreamExt;
    use once_cell::sync::Lazy;

    use super::*;

    macro_rules! traverse_check {
        ( $range:expr, $traverse_conf:expr ) => {
            async move {
                let (hb, keys) = crate::test::hb_put!($range).await?;
                let stream = hb.traverse($traverse_conf).await?;
                tokio::pin!(stream);
                let mut res = vec![];
                while let Some(Ok(key_data)) = stream.next().await {
                    res.push(key_data.key);
                }
                Ok::<(Vec<Vec<u8>>, Vec<Vec<u8>>), HyperbeeError>((keys, res))
            }
        };
    }

    macro_rules! call_attr {
        ( $traverse_conf:expr, $attr:ident, $val:expr ) => {
            $traverse_conf.$attr($val)
        };
    }

    macro_rules! multiple_attrs {
        ( $conf:expr$(,)?) => {
            $conf
        };
        ( $conf:expr,  $label:ident = $val:expr) => {
            call_attr!($conf, $label, $val)
        };
        ( $conf:expr,  $label:ident = $val:expr, $($tail:tt)+) => {{
            multiple_attrs!(call_attr!($conf, $label, $val), $($tail)*)
        }};
    }

    macro_rules! conf_with {
        () => {{
            let conf = TraverseConfigBuilder::default();
            conf.build()

        }};
        ( $($attrs:tt)+ ) => {{
            let mut conf = TraverseConfigBuilder::default();
            let conf = multiple_attrs!(conf, $($attrs)*);
            conf.build()
        }};
    }

    macro_rules! traverse_test {
        ($($attrs:tt)*) => {
            async move {
            let conf = conf_with!($($attrs)*)?;
            let out = traverse_check!(0..10, conf).await?;
            Ok::<(Vec<Vec<u8>>, Vec<Vec<u8>>), HyperbeeError>(out)
            }
        }
    }

    fn to_limit(x: usize) -> LimitValue {
        Finite(x.to_string().into_bytes())
    }

    #[tokio::test]
    async fn fix_usize_underflow_when_matched_max_val_inclusive_and_reversed(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (hb, mut keys) = crate::test::hb_put!(0..10).await?;
        let conf = TraverseConfigBuilder::default()
            .max_value(5.into())
            .max_inclusive(false)
            .reversed(true)
            .build()?;
        let stream = hb.traverse(conf).await?;
        let res: Vec<Vec<u8>> = stream
            .collect::<Vec<KeyDataResult>>()
            .await
            .into_iter()
            .map(|x| x.unwrap().key)
            .collect();
        keys.reverse();
        assert_eq!(res, keys[5..]);
        Ok(())
    }

    #[tokio::test]
    async fn fix_match_last_key_exclusive_in_leaf() -> Result<(), Box<dyn std::error::Error>> {
        let (hb, keys) = crate::test::hb_put!(0..10).await?;
        let conf = TraverseConfigBuilder::default()
            .min_value(3.into())
            .min_inclusive(false)
            .build()?;
        let stream = hb.traverse(conf).await?;
        let res: Vec<Vec<u8>> = stream
            .collect::<Vec<KeyDataResult>>()
            .await
            .into_iter()
            .map(|x| x.unwrap().key)
            .collect();
        assert_eq!(res, keys[4..]);
        Ok(())
    }

    #[tokio::test]
    async fn fix_match_last_key_exclusive_in_node() -> Result<(), Box<dyn std::error::Error>> {
        let (hb, keys) = crate::test::hb_put!(0..10).await?;
        let conf = TraverseConfigBuilder::default()
            .min_value(4.into())
            .min_inclusive(false)
            .build()?;
        let stream = hb.traverse(conf).await?;
        let res: Vec<Vec<u8>> = stream
            .collect::<Vec<KeyDataResult>>()
            .await
            .into_iter()
            .map(|x| x.unwrap().key)
            .collect();
        assert_eq!(res, keys[5..]);
        Ok(())
    }
    static MAX: Lazy<LimitValue> = Lazy::new(|| to_limit(7));
    static MIN: Lazy<LimitValue> = Lazy::new(|| to_limit(3));

    #[tokio::test]
    async fn min_eq_max_inf() -> Result<(), Box<dyn std::error::Error>> {
        let (_input_keys, resulting_keys) =
            traverse_test!(max_value = LimitValue::Infinite(InfiniteKeys::Negative)).await?;
        assert_eq!(resulting_keys, Vec::<Vec<u8>>::new());
        Ok(())
    }

    #[tokio::test]
    async fn min_eq_max_fin() -> Result<(), Box<dyn std::error::Error>> {
        let (input_keys, resulting_keys) =
            traverse_test!(min_value = 5.into(), max_value = 5.into()).await?;
        assert_eq!(resulting_keys, input_keys[5..6]);

        assert!(traverse_test!(
            min_value = 5.into(),
            max_value = 5.into(),
            min_inclusive = false
        )
        .await
        .is_err());

        assert!(traverse_test!(
            min_value = 5.into(),
            max_value = 5.into(),
            max_inclusive = false
        )
        .await
        .is_err());

        assert!(traverse_test!(
            min_value = 5.into(),
            max_value = 5.into(),
            min_inclusive = false,
            max_inclusive = false
        )
        .await
        .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn forwards() -> Result<(), Box<dyn std::error::Error>> {
        let (input_keys, resulting_keys) = traverse_test!().await?;
        assert_eq!(input_keys, resulting_keys);
        Ok(())
    }

    #[tokio::test]
    async fn reversed() -> Result<(), Box<dyn std::error::Error>> {
        let (mut input_keys, resulting_keys) = traverse_test!(reversed = true).await?;
        input_keys.reverse();
        assert_eq!(input_keys, resulting_keys);
        Ok(())
    }

    #[tokio::test]
    async fn min_exclusive_max_exclusive_backwards() -> Result<(), Box<dyn std::error::Error>> {
        let (mut input_keys, resulting_keys) = traverse_test!(
            reversed = true,
            min_value = MIN.clone(),
            max_value = MAX.clone(),
            max_inclusive = false,
            min_inclusive = false
        )
        .await?;
        input_keys.reverse();
        assert_eq!(input_keys[3..6], resulting_keys);
        Ok(())
    }

    #[tokio::test]
    async fn min_max_exclusive_backwards() -> Result<(), Box<dyn std::error::Error>> {
        let (mut input_keys, resulting_keys) = traverse_test!(
            reversed = true,
            min_value = MIN.clone(),
            max_value = MAX.clone(),
            max_inclusive = false
        )
        .await?;
        input_keys.reverse();
        assert_eq!(input_keys[3..7], resulting_keys);
        Ok(())
    }

    #[tokio::test]
    async fn min_exclusive_max_backwards() -> Result<(), Box<dyn std::error::Error>> {
        let (mut input_keys, resulting_keys) = traverse_test!(
            reversed = true,
            min_value = MIN.clone(),
            max_value = MAX.clone(),
            min_inclusive = false
        )
        .await?;
        input_keys.reverse();
        assert_eq!(input_keys[2..6], resulting_keys);
        Ok(())
    }

    #[tokio::test]
    async fn max() -> Result<(), Box<dyn std::error::Error>> {
        let (input_keys, resulting_keys) = traverse_test!(max_value = MAX.clone()).await?;
        assert_eq!(input_keys[..8], resulting_keys);
        Ok(())
    }

    #[tokio::test]
    async fn max_exclusive() -> Result<(), Box<dyn std::error::Error>> {
        let (input_keys, resulting_keys) =
            traverse_test!(max_inclusive = false, max_value = MAX.clone()).await?;
        assert_eq!(input_keys[..7], resulting_keys);
        Ok(())
    }

    #[tokio::test]
    async fn min() -> Result<(), Box<dyn std::error::Error>> {
        let (input_keys, resulting_keys) = traverse_test!(min_value = MIN.clone()).await?;
        assert_eq!(resulting_keys, input_keys[3..]);
        Ok(())
    }

    #[tokio::test]
    async fn min_exclusive() -> Result<(), Box<dyn std::error::Error>> {
        let (input_keys, resulting_keys) =
            traverse_test!(min_value = MIN.clone(), min_inclusive = false).await?;
        assert_eq!(resulting_keys, input_keys[4..]);
        Ok(())
    }

    #[tokio::test]
    async fn min_max() -> Result<(), Box<dyn std::error::Error>> {
        let (input_keys, resulting_keys) =
            traverse_test!(min_value = MIN.clone(), max_value = MAX.clone()).await?;
        assert_eq!(resulting_keys, input_keys[3..8]);
        Ok(())
    }

    #[tokio::test]
    async fn min_max_inclusive() -> Result<(), Box<dyn std::error::Error>> {
        let (input_keys, resulting_keys) = traverse_test!(
            min_value = MIN.clone(),
            max_value = MAX.clone(),
            max_inclusive = false
        )
        .await?;
        assert_eq!(resulting_keys, input_keys[3..7]);
        Ok(())
    }

    #[tokio::test]
    async fn min_inclusive_max() -> Result<(), Box<dyn std::error::Error>> {
        let (input_keys, resulting_keys) = traverse_test!(
            min_value = MIN.clone(),
            max_value = MAX.clone(),
            min_inclusive = false
        )
        .await?;
        assert_eq!(resulting_keys, input_keys[4..8]);
        Ok(())
    }

    #[tokio::test]
    async fn min_exclusive_max_exclusive() -> Result<(), Box<dyn std::error::Error>> {
        let (input_keys, resulting_keys) = traverse_test!(
            min_value = MIN.clone(),
            max_value = MAX.clone(),
            max_inclusive = false,
            min_inclusive = false
        )
        .await?;
        assert_eq!(resulting_keys, input_keys[4..7]);
        Ok(())
    }
}
