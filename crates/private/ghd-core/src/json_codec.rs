//! Typed JSON object codec bridge over `kernal_api::json`.
//!
//! `ghd` depends exclusively on `kernal_api::json` (no direct `serde` or
//! `serde_json` dependency). Domain types implement [`ToJsonValue`] and parse
//! via [`ObjectReader`] so business logic never passes untyped
//! `BTreeMap<String, Value>` bags across module boundaries.

use kernal_api::json::{self, Layout, Value};
use std::collections::BTreeMap;
use std::io;

/// Convert a typed domain record into a `kernal_api::json::Value`.
pub trait ToJsonValue {
    fn to_json_value(&self) -> Value;
}

/// Encode any [`ToJsonValue`] domain record with `kernal_api::json`.
pub fn encode_struct(value: &impl ToJsonValue, layout: Layout) -> io::Result<Vec<u8>> {
    json::encode(&value.to_json_value(), layout).map_err(io::Error::other)
}

/// Encode a dynamic key-value projection (such as requested GraphQL/PR fields).
pub fn encode_map(fields: BTreeMap<String, Value>, layout: Layout) -> io::Result<Vec<u8>> {
    json::encode(&Value::Object(fields), layout).map_err(io::Error::other)
}

/// Parse a JSON byte slice into an owned object map.
pub fn parse_object(bytes: &[u8]) -> io::Result<BTreeMap<String, Value>> {
    match json::parse(bytes).map_err(io::Error::other)? {
        Value::Object(map) => Ok(map),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected JSON object",
        )),
    }
}

/// Borrowed typed field extractor over a JSON object map.
#[derive(Clone, Copy)]
pub struct ObjectReader<'a> {
    map: &'a BTreeMap<String, Value>,
}

impl<'a> ObjectReader<'a> {
    pub fn from_map(map: &'a BTreeMap<String, Value>) -> Self {
        Self { map }
    }

    pub fn from_value(value: &'a Value) -> Option<Self> {
        match value {
            Value::Object(map) => Some(Self { map }),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&'a Value> {
        self.map.get(key)
    }

    pub fn str(&self, key: &str) -> Option<&'a str> {
        match self.map.get(key) {
            Some(Value::String(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn bool(&self, key: &str) -> Option<bool> {
        match self.map.get(key) {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    pub fn u64(&self, key: &str) -> Option<u64> {
        match self.map.get(key) {
            Some(Value::Unsigned(v)) => Some(*v),
            Some(Value::Signed(v)) if *v >= 0 => u64::try_from(*v).ok(),
            _ => None,
        }
    }

    pub fn array(&self, key: &str) -> Option<&'a [Value]> {
        match self.map.get(key) {
            Some(Value::Array(items)) => Some(items.as_slice()),
            _ => None,
        }
    }

    pub fn object(&self, key: &str) -> Option<Self> {
        self.map.get(key).and_then(Self::from_value)
    }

    pub fn raw(&self) -> &'a BTreeMap<String, Value> {
        self.map
    }
}

/// Builder for serializing typed domain structs into `kernal_api::json::Value`.
#[derive(Default)]
pub struct ObjectWriter {
    fields: BTreeMap<String, Value>,
}

impl ObjectWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn field_str(mut self, key: &str, value: impl Into<String>) -> Self {
        self.fields.insert(key.into(), Value::String(value.into()));
        self
    }

    pub fn field_u64(mut self, key: &str, value: u64) -> Self {
        self.fields.insert(key.into(), Value::Unsigned(value));
        self
    }

    pub fn field_i64(mut self, key: &str, value: i64) -> Self {
        self.fields.insert(key.into(), Value::Signed(value));
        self
    }

    pub fn field_opt_u64(mut self, key: &str, value: Option<u64>) -> Self {
        self.fields
            .insert(key.into(), value.map_or(Value::Null, Value::Unsigned));
        self
    }

    pub fn field_bool(mut self, key: &str, value: bool) -> Self {
        self.fields.insert(key.into(), Value::Bool(value));
        self
    }

    pub fn field_value(mut self, key: &str, value: Value) -> Self {
        self.fields.insert(key.into(), value);
        self
    }

    pub fn field_struct(self, key: &str, value: &impl ToJsonValue) -> Self {
        self.field_value(key, value.to_json_value())
    }

    pub fn field_strings(mut self, key: &str, values: &[String]) -> Self {
        self.fields.insert(
            key.into(),
            Value::Array(values.iter().cloned().map(Value::String).collect()),
        );
        self
    }

    pub fn field_opt_strings(mut self, key: &str, values: Option<&[String]>) -> Self {
        let value = match values {
            Some(items) => Value::Array(items.iter().cloned().map(Value::String).collect()),
            None => Value::Null,
        };
        self.fields.insert(key.into(), value);
        self
    }

    pub fn field_array(mut self, key: &str, values: Vec<Value>) -> Self {
        self.fields.insert(key.into(), Value::Array(values));
        self
    }

    pub fn field_struct_map<V: ToJsonValue>(
        mut self,
        key: &str,
        entries: &BTreeMap<String, V>,
    ) -> Self {
        let map = entries
            .iter()
            .map(|(k, v)| (k.clone(), v.to_json_value()))
            .collect();
        self.fields.insert(key.into(), Value::Object(map));
        self
    }

    pub fn field_u64_map(mut self, key: &str, entries: &BTreeMap<String, u64>) -> Self {
        let map = entries
            .iter()
            .map(|(k, v)| (k.clone(), Value::Unsigned(*v)))
            .collect();
        self.fields.insert(key.into(), Value::Object(map));
        self
    }

    pub fn field_value_map(mut self, key: &str, entries: BTreeMap<String, Value>) -> Self {
        self.fields.insert(key.into(), Value::Object(entries));
        self
    }

    pub fn extend_from(mut self, value: Value) -> Self {
        if let Value::Object(map) = value {
            self.fields.extend(map);
        }
        self
    }

    pub fn finish(self) -> Value {
        Value::Object(self.fields)
    }
}
