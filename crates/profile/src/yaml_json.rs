//! YAML text to a `serde_json::Value`, read the way the Go version's
//! yaml.v3 read it. Shared with `build.rs` (which converts the built-in
//! profiles at build time), so it depends only on serde, serde_json and
//! serde-saphyr.
//!
//! - Mapping keys keep their text: `{0: lte_band}` gives the key `"0"`,
//!   `{on: …}` the key `"on"`.
//! - Only `true` / `false` are booleans; `yes`, `no`, `on`, `off` stay text
//!   (yaml.v3 did the same for untyped values).
//! - Integers written with leading zeros (`0801`) stay text, so a PID or an
//!   MNC keeps its digits.
//! - Duplicate keys, several documents and non-finite floats are errors.

use std::fmt;

use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// Parses one YAML document into JSON.
pub fn yaml_to_json(src: &str) -> Result<Value, String> {
    let options = serde_saphyr::options! {
        strict_booleans: true,
        leading_zero_numbers_as_strings: true,
        with_snippet: false,
    };
    serde_saphyr::from_str_with_options::<Json>(src, options).map(|j| j.0).map_err(|e| e.to_string())
}

struct Json(Value);

impl<'de> serde::Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Json, D::Error> {
        d.deserialize_any(ValueVisitor).map(Json)
    }
}

struct ValueSeed;

impl<'de> DeserializeSeed<'de> for ValueSeed {
    type Value = Value;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(ValueVisitor)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a YAML value")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Number::from_f64(v).map(Value::Number).ok_or_else(|| E::custom(format!("{v} is not a finite number")))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_string()))
    }
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
    fn visit_newtype_struct<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(v) = seq.next_element_seed(ValueSeed)? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(k) = map.next_key_seed(KeySeed)? {
            let v = map.next_value_seed(ValueSeed)?;
            if out.contains_key(&k) {
                return Err(de::Error::custom(format!("key {k:?} given twice")));
            }
            out.insert(k, v);
        }
        Ok(Value::Object(out))
    }
}

/// Reads a mapping key as its text.
struct KeySeed;

impl<'de> DeserializeSeed<'de> for KeySeed {
    type Value = String;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<String, D::Error> {
        d.deserialize_str(KeyVisitor)
    }
}

struct KeyVisitor;

impl Visitor<'_> for KeyVisitor {
    type Value = String;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a plain mapping key")
    }
    fn visit_str<E>(self, v: &str) -> Result<String, E> {
        Ok(v.to_string())
    }
    fn visit_string<E>(self, v: String) -> Result<String, E> {
        Ok(v)
    }
    fn visit_bool<E>(self, v: bool) -> Result<String, E> {
        Ok(v.to_string())
    }
    fn visit_i64<E>(self, v: i64) -> Result<String, E> {
        Ok(v.to_string())
    }
    fn visit_u64<E>(self, v: u64) -> Result<String, E> {
        Ok(v.to_string())
    }
    fn visit_f64<E>(self, v: f64) -> Result<String, E> {
        Ok(v.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalars_read_like_yaml_v3() {
        let v = yaml_to_json(
            "a: {0: x, 1.4: y, on: z}\nb: [on, off, yes, no, y, true, 0801, 01, 0x1F, 1.5, -3, ~, '', 5s, 1:3:5]\n",
        )
        .unwrap();
        assert_eq!(v["a"], serde_json::json!({"0": "x", "1.4": "y", "on": "z"}));
        assert_eq!(
            v["b"],
            serde_json::json!([
                "on", "off", "yes", "no", "y", true, "0801", "01", 31, 1.5, -3, null, "", "5s", "1:3:5"
            ])
        );
    }

    #[test]
    fn mistakes_are_errors() {
        assert!(yaml_to_json("a: 1\na: 2\n").is_err());
        assert!(yaml_to_json("a: 1\n---\nb: 2\n").is_err());
        assert!(yaml_to_json("a: .inf\n").is_err());
        assert!(yaml_to_json("a: [1\n").is_err());
    }

    #[test]
    fn blocks_and_anchors() {
        let v = yaml_to_json("t: |\n  +X: 1\n  OK\nx: &a {p: 1}\ny: {<<: *a, q: 2}\n").unwrap();
        assert_eq!(v["t"], "+X: 1\nOK\n");
        assert_eq!(v["y"], serde_json::json!({"p": 1, "q": 2}));
    }
}
