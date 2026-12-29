//! Objects as JSON. In the database, they are MessagePack with the names of the fields.

use std::fmt::{self, Display, Formatter};

use rmpv::Value;
use serde_json::Map;
use staticdb_store::Part;

use crate::Result;

/// Turns the JSON of an object into the bytes that are saved.
///
/// The keys have to be in it, or the program would find an object that says it is another one.
pub fn to_bytes(json: &str, keys: &[Part<'_>]) -> Result<Vec<u8>> {
    let object: Map<String, serde_json::Value> = serde_json::from_str(json)
        .map_err(|problem| format!("this is not an object in JSON: {problem}"))?;
    for key in keys {
        let key: serde_json::Value = match *key {
            Part::Text(text) => text.into(),
            Part::Number(number) => number.into(),
            Part::Bytes(bytes) => String::from_utf8_lossy(bytes).into(),
        };
        if !object.values().any(|value| *value == key) {
            return Err(format!("no field of the object is {key}, as its address says").into());
        }
    }
    Ok(rmp_serde::to_vec_named(&object)?)
}

/// Shows these bytes as JSON, or gives `None` if they are not an object.
pub fn to_json(mut bytes: &[u8]) -> Option<String> {
    let value = rmpv::decode::read_value(&mut bytes).ok()?;
    let fields = value.as_map()?;
    let is_object = bytes.is_empty() && fields.iter().all(|(name, _)| name.is_str());
    is_object.then(|| Json(&value).to_string())
}

/// JSON does not have everything that can be in an object. The rest is written in a way that is not JSON,
/// so that nobody can save it again as something else.
struct Json<'a>(&'a Value);

impl Display for Json<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let comma = |at| if at > 0 { ", " } else { "" };
        match self.0 {
            Value::Nil => f.write_str("null"),
            Value::Boolean(value) => write!(f, "{value}"),
            Value::Integer(value) => write!(f, "{value}"),
            Value::F32(value) => write!(f, "{value:?}"),
            Value::F64(value) => write!(f, "{value:?}"),
            Value::String(value) => match value.as_str() {
                Some(text) => write!(f, "{}", serde_json::Value::from(text)),
                None => write!(f, "<{} bytes>", value.as_bytes().len()),
            },
            Value::Binary(bytes) | Value::Ext(_, bytes) => write!(f, "<{} bytes>", bytes.len()),
            Value::Array(values) => {
                f.write_str("[")?;
                for (at, value) in values.iter().enumerate() {
                    write!(f, "{}{}", comma(at), Json(value))?;
                }
                f.write_str("]")
            }
            Value::Map(fields) => {
                f.write_str("{")?;
                for (at, (name, value)) in fields.iter().enumerate() {
                    write!(f, "{}{}: {}", comma(at), Json(name), Json(value))?;
                }
                f.write_str("}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_comes_back_as_it_was() {
        let json = r#"{"id": "a\"b\n", "z": 1, "a": -5, "x": 1.0, "y": 1e300, "n": null, "l": [true, {"é": []}], "m": {}}"#;
        let bytes = to_bytes(json, &["a\"b\n".into()]).unwrap();
        assert_eq!(to_json(&bytes).unwrap(), json);
        // The same bytes are in a test of the library and in one of the Python package.
        let bytes = to_bytes(
            r#"{"user": "user1", "order_id": 17, "price": 1000}"#,
            &["user1".into(), 17.into()],
        );
        let expected = b"\x83\xA4user\xA5user1\xA8order_id\x11\xA5price\xCD\x03\xE8";
        assert_eq!(bytes.unwrap(), expected);
    }

    #[test]
    fn what_json_does_not_have_cannot_be_saved_again() {
        let odd = [
            Value::Binary(vec![1, 2]),
            Value::Ext(5, vec![1, 2]),
            Value::Map(vec![(Value::from(1), Value::Nil)]),
            Value::F64(f64::NAN),
            Value::F32(f32::INFINITY),
        ];
        for value in odd {
            let object = Value::Map(vec![(Value::from("id"), value)]);
            let mut bytes = Vec::with_capacity(16);
            rmpv::encode::write_value(&mut bytes, &object).unwrap();
            let json = to_json(&bytes).unwrap();
            assert!(to_bytes(&json, &[]).is_err(), "{json}");
        }
    }

    #[test]
    fn only_objects_are_shown() {
        let object = to_bytes(r#"{"id": "a"}"#, &[]).unwrap();
        let cut = &object[..object.len() - 1];
        let longer = [&object[..], b"a"].concat();
        for bytes in [
            cut,
            &longer,
            b"",
            b"text",
            b"\x89PNG\r\n",
            b"\x93\x01\x02\x03",
            b"\x81\x01\x02",
        ] {
            assert_eq!(to_json(bytes), None, "{bytes:?}");
        }
        for json in [
            "",
            "5",
            "[]",
            r#""a""#,
            r#"{"a": 1"#,
            r#"{"a": 1} 5"#,
            "{a: 1}",
        ] {
            assert!(to_bytes(json, &[]).is_err(), "{json}");
        }
    }
}
