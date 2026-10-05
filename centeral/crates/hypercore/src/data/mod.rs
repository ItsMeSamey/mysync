use crate::common::{HypercoreError, NodeByteRange, Store, StoreInfo, StoreInfoInstruction};
use futures::future::Either;

/// Block store
#[derive(Debug, Default)]
pub(crate) struct BlockStore {}

impl BlockStore {
    pub(crate) fn append_batch<A: AsRef<[u8]>, B: AsRef<[A]>>(
        &self,
        batch: B,
        batch_length: usize,
        byte_length: u64,
    ) -> StoreInfo {
        let mut buffer: Vec<u8> = Vec::with_capacity(batch_length);
        for data in batch.as_ref().iter() {
            buffer.extend_from_slice(data.as_ref());
        }
        StoreInfo::new_content_owned(Store::Data, byte_length, buffer.into_boxed_slice())
    }

    pub(crate) fn put(&self, value: &[u8], offset: u64) -> StoreInfo {
        StoreInfo::new_content(Store::Data, offset, value)
    }

    pub(crate) fn put_owned(&self, value: Vec<u8>, offset: u64) -> StoreInfo {
        StoreInfo::new_content_owned(Store::Data, offset, value.into_boxed_slice())
    }

    pub(crate) fn read(
        &self,
        byte_range: &NodeByteRange,
        info: Option<StoreInfo>,
    ) -> Result<Either<StoreInfoInstruction, Box<[u8]>>, HypercoreError> {
        if let Some(info) = info {
            let data = info.data.ok_or_else(|| HypercoreError::CorruptStorage {
                store: Store::Data,
                context: Some("block read returned no data".into()),
            })?;
            Ok(Either::Right(data.into_boxed_slice()))
        } else {
            Ok(Either::Left(StoreInfoInstruction::new_content(
                Store::Data,
                byte_range.index,
                byte_range.length,
            )))
        }
    }

    /// Clears a segment, returns infos to write to storage.
    pub(crate) fn clear(&self, start: u64, length: u64) -> StoreInfo {
        StoreInfo::new_delete(Store::Data, start, length)
    }
}
