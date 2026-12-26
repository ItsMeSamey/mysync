//! Streaming guard for unsupported reserved enrollment registry markers.
//! This prerequisite accepts only the legacy shape. No reserved persistence
//! codec or live route is enabled. Keep unrelated ordinary fields and serde
//! defaults/known duplicate checks exactly as before; never materialize an
//! unknown value, a second JSON tree, or an unbounded registry preparse.
use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor, value},
};
use std::fmt;

fn reserved(key: &str) -> bool {
    key.starts_with("reserved_enrollment_")
        || key.starts_with("reserved_admission_")
        || key.starts_with("reserved_admissions_")
}

pub(super) fn deserialize<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(Guard(deserializer))
}

struct Guard<D>(D);

impl<'de, D: Deserializer<'de>> Deserializer<'de> for Guard<D> {
    type Error = D::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.0.deserialize_any(GuardVisitor(visitor))
    }
    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.0.deserialize_map(GuardVisitor(visitor))
    }
    fn deserialize_struct<V: Visitor<'de>>(
        self, name: &'static str, fields: &'static [&'static str], visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.0.deserialize_struct(name, fields, GuardVisitor(visitor))
    }
    fn is_human_readable(&self) -> bool { self.0.is_human_readable() }

    // Only a struct/map root is guarded. Its original visitor continues to
    // own every value/default and ordinary unknown-field decision.
    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct
        enum identifier ignored_any
    }
}

struct GuardVisitor<V>(V);
impl<'de, V: Visitor<'de>> Visitor<'de> for GuardVisitor<V> {
    type Value = V::Value;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { self.0.expecting(f) }
    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
        self.0.visit_map(GuardMap(map))
    }
    fn visit_seq<S: SeqAccess<'de>>(self, seq: S) -> Result<Self::Value, S::Error> {
        // Legacy non-map struct representation has no keys to guard.
        self.0.visit_seq(seq)
    }
}

struct GuardMap<M>(M);
impl<'de, M: MapAccess<'de>> MapAccess<'de> for GuardMap<M> {
    type Error = M::Error;
    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error> {
        self.0.next_key_seed(GuardKeySeed(seed))
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Self::Error> {
        self.0.next_value_seed(seed)
    }
    fn size_hint(&self) -> Option<usize> { self.0.size_hint() }
}

struct GuardKeySeed<K>(K);
impl<'de, K: DeserializeSeed<'de>> DeserializeSeed<'de> for GuardKeySeed<K> {
    type Value = K::Value;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_identifier(GuardKeyVisitor(self.0))
    }
}

struct GuardKeyVisitor<K>(K);
impl<'de, K: DeserializeSeed<'de>> Visitor<'de> for GuardKeyVisitor<K> {
    type Value = K::Value;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("registry field identifier") }
    fn visit_borrowed_str<E: de::Error>(self, key: &'de str) -> Result<Self::Value, E> {
        if reserved(key) { return Err(E::custom("unsupported reserved enrollment registry marker")); }
        self.0.deserialize(value::BorrowedStrDeserializer::<E>::new(key))
    }
    fn visit_str<E: de::Error>(self, key: &str) -> Result<Self::Value, E> {
        if reserved(key) { return Err(E::custom("unsupported reserved enrollment registry marker")); }
        self.0.deserialize(value::StrDeserializer::<E>::new(key))
    }
    fn visit_string<E: de::Error>(self, key: String) -> Result<Self::Value, E> {
        if reserved(&key) { return Err(E::custom("unsupported reserved enrollment registry marker")); }
        self.0.deserialize(value::StringDeserializer::<E>::new(key))
    }
}
