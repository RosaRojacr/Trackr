//! A duplicate JSON member has no unique field address. Leave the entire descriptor literal
//! instead of showing (and potentially editing) only the last occurrence accepted by `Value`.
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

struct Unique(Value);

pub(super) fn parse(raw: &str) -> Option<Value> { serde_json::from_str::<Unique>(raw).ok().map(|v| v.0) }

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Json).map(Unique)
    }
}

struct Json;
impl<'de> Visitor<'de> for Json {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("an unambiguous JSON value") }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> { Ok(v.into()) }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> { Ok(v.into()) }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> { Ok(v.into()) }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> { Ok(v.into()) }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> { Ok(v.into()) }
    fn visit_string<E>(self, v: String) -> Result<Value, E> { Ok(v.into()) }
    fn visit_unit<E>(self) -> Result<Value, E> { Ok(Value::Null) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(Unique(v)) = seq.next_element()? { values.push(v); }
        Ok(Value::Array(values))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut object: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some((k, Unique(v))) = object.next_entry::<String, Unique>()? {
            if values.insert(k, v).is_some() { return Err(de::Error::custom("duplicate JSON member")); }
        }
        Ok(Value::Object(values))
    }
}
