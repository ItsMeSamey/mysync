//! Blob-only decoding for the non-following file fold, without retrying object
//! roots through the full owned decoder. Non-object roots retain that decoder.

use crate::{BlobId, Result};
use serde::de::value::{BorrowedStrDeserializer, MapAccessDeserializer};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::fmt;

pub(super) fn decode(value: &[u8]) -> Result<Option<BlobId>> {
    // Legacy positional structs go directly to the unchanged owned decoder.
    let object = value
        .iter()
        .copied()
        .find(|&byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        == Some(b'{');
    if object {
        // The same field grammar and JSON visitor checks preserve owned errors.
        // from_slice checks end-of-document only after successful deserialization.
        let projected: FileValue = serde_json::from_slice(value)?;
        return Ok(projected.blob);
    }
    Ok(serde_json::from_slice::<crate::FileValue>(value)?.blob)
}

// Derive preserves required fields, missing optional map fields, known-field
// duplicates (including after null), escaped names and unknown-field IgnoredAny.
#[derive(Deserialize)]
struct FileValue {
    #[serde(rename = "executable")]
    _executable: bool,
    #[serde(rename = "linkname")]
    _linkname: Option<ValidatedString>,
    blob: Option<BlobId>,
    #[serde(rename = "metadata")]
    _metadata: Option<ValidatedJson>,
}

struct ValidatedString;

impl<'de> Deserialize<'de> for ValidatedString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct StringVisitor;

        impl<'de> Visitor<'de> for StringVisitor {
            type Value = ValidatedString;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(ValidatedString)
            }
        }

        deserializer.deserialize_str(StringVisitor)
    }
}

// Unlike IgnoredAny, deserialize_any applies Value's normal JSON numeric and
// recursion checks in the original enclosing deserializer. Ordinary values need
// no owned metadata tree; special first-key maps delegate their subtree below.
struct ValidatedJson;

impl<'de> Deserialize<'de> for ValidatedJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct JsonVisitor;

        impl<'de> Visitor<'de> for JsonVisitor {
            type Value = ValidatedJson;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("any valid JSON value")
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(ValidatedJson)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(ValidatedJson)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(ValidatedJson)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(ValidatedJson)
            }

            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(ValidatedJson)
            }

            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(ValidatedJson)
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while sequence.next_element::<ValidatedJson>()?.is_some() {}
                Ok(ValidatedJson)
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let Some(first) = map.next_key::<MetadataKey>()? else {
                    return Ok(ValidatedJson);
                };
                if let Some(key) = first.0 {
                    // Value classifies only the FIRST key specially. Replay it
                    // into the real visitor so unified features choose its
                    // Number, RawValue or ordinary-object behavior. This also
                    // handles synthetic NumberDeserializer maps without adding
                    // a JSON recursion level or assuming a literal object.
                    drop(serde_json::Value::deserialize(MapAccessDeserializer::new(
                        ReplayFirstKey {
                            key: Some(key),
                            map,
                        },
                    ))?);
                    // Do not drain or check the map here. A special Value branch
                    // may consume one value only; the original JSON deserializer
                    // owns end_map and its exact error/position precedence.
                    return Ok(ValidatedJson);
                }
                map.next_value::<ValidatedJson>()?;
                while map.next_key::<ValidatedString>()?.is_some() {
                    // Later private names are ordinary keys, as in Value. Every
                    // value is checked, including values overwritten by a key.
                    map.next_value::<ValidatedJson>()?;
                }
                Ok(ValidatedJson)
            }
        }

        deserializer.deserialize_any(JsonVisitor)
    }
}

struct MetadataKey(Option<&'static str>);

impl<'de> Deserialize<'de> for MetadataKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct KeyVisitor;

        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = MetadataKey;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a string key")
            }

            fn visit_str<E: de::Error>(self, key: &str) -> std::result::Result<Self::Value, E> {
                Ok(MetadataKey(match key {
                    "$serde_json::private::Number" => Some("$serde_json::private::Number"),
                    "$serde_json::private::RawValue" => Some("$serde_json::private::RawValue"),
                    _ => None,
                }))
            }
        }

        deserializer.deserialize_str(KeyVisitor)
    }
}

// The first decoded key has already been consumed, but its value has not. Replay
// only that known key; all remaining input and errors belong to the original map.
struct ReplayFirstKey<A> {
    key: Option<&'static str>,
    map: A,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for ReplayFirstKey<A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> std::result::Result<Option<K::Value>, Self::Error> {
        if let Some(key) = self.key.take() {
            seed.deserialize(BorrowedStrDeserializer::<A::Error>::new(key))
                .map(Some)
        } else {
            self.map.next_key_seed(seed)
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.map.next_value_seed(seed)
    }

    fn size_hint(&self) -> Option<usize> {
        // The supported JSON and synthetic maps return None. Preserve their
        // hint rather than inventing an entry count for a pending first value.
        self.map.size_hint()
    }
}
