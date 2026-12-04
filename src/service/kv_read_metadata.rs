//! Validate historical KV rows without retaining their byte values during a read scan.
use centeral_core::kv::Revision;
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::borrow::Cow;
use std::fmt;

// Keep KvOp's field order and Serde name, including its positional sequence form.
#[derive(Deserialize)]
#[serde(rename = "KvOp")]
pub(super) struct KvOp<'a> {
    #[serde(borrow)]
    pub(super) key: Cow<'a, str>,
    #[serde(rename = "value")]
    _value: Option<DiscardBytes>,
    pub(super) revision: Revision,
}

struct DiscardBytes;

impl<'de> Deserialize<'de> for DiscardBytes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BytesVisitor;

        impl<'de> Visitor<'de> for BytesVisitor {
            type Value = DiscardBytes;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a sequence")
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                // Match Vec<u8>'s complete element validation, without building a Vec.
                while sequence.next_element::<u8>()?.is_some() {}
                Ok(DiscardBytes)
            }
        }

        deserializer.deserialize_seq(BytesVisitor)
    }
}

pub(super) fn decode(bytes: &[u8]) -> centeral_core::Result<KvOp<'_>> {
    let operation: KvOp<'_> = serde_json::from_slice(bytes)?;
    // As in KvOp::decode, syntax/type/trailing-input errors precede key validation.
    if operation.key.is_empty() || operation.key.len() > 4096 {
        return Err(centeral_core::Error::Protocol(
            "invalid KV key length".into(),
        ));
    }
    Ok(operation)
}
