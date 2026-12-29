//! Values: from sentences, as MessagePack in the database, and as text for people and for programs.

use std::fmt::Write;

use rmpv::Value;
use serde_json::Value as JsonValue;
use staticdb_store::{KeyField, KeyType, OwnedPart, Part};

use crate::Result;
use crate::sentence::Given;

#[cfg(test)]
mod tests;

/// Names and values. This is also what an object is in the database.
pub type Row = Vec<(Value, Value)>;

/// The most characters of a value in a table.
const WIDEST: usize = 40;

impl Given {
    /// JSON is what it says, and everything else is text.
    pub fn value(&self) -> Result<Value> {
        match serde_json::from_str(&self.text) {
            Ok(json) if !self.is_quoted => from_json(json),
            _ => Ok(self.text.as_str().into()),
        }
    }

    /// The same for a partition key or an ID. The collection knows its type.
    pub fn key(&self, KeyField { name, ty }: &KeyField) -> Result<Value> {
        let text = self.text.as_str();
        let (value, what) = match ty {
            KeyType::Text => (Some(text.into()), ""),
            KeyType::Number => (text.parse::<i64>().ok().map(Value::from), "a whole number"),
            KeyType::Bytes => (from_hex(text).map(Value::from), "bytes like 0x0aff"),
        };
        match value {
            Some(value) => Ok(value),
            None => fail!("{name} is {what}, so {text} does not fit."),
        }
    }
}

fn from_json(json: JsonValue) -> Result<Value> {
    Ok(match json {
        JsonValue::Null => Value::Nil,
        JsonValue::Bool(value) => value.into(),
        JsonValue::String(text) => text.into(),
        JsonValue::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(whole), ..) => whole.into(),
            (_, Some(whole), _) => whole.into(),
            (.., Some(fraction)) if number.is_f64() => fraction.into(),
            // A whole number would lose digits as a fraction.
            _ => fail!("{number} does not fit in 64 bits. In quotes, it is text."),
        },
        JsonValue::Array(values) => {
            let values: Result<Vec<_>> = values.into_iter().map(from_json).collect();
            values?.into()
        }
        JsonValue::Object(fields) => {
            let field = |(name, value): (String, _)| Ok((name.into(), from_json(value)?));
            let fields: Result<Row> = fields.into_iter().map(field).collect();
            fields?.into()
        }
    })
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.strip_prefix("0x")?.chars();
    let digits: Option<Vec<_>> = digits.map(|digit| digit.to_digit(16)).collect();
    let byte = |pair: &[u32]| u8::try_from(pair[0] * 16 + pair.get(1)?).ok();
    digits?.chunks(2).map(byte).collect()
}

/// A key as the store wants it.
pub fn to_part(key: &Value) -> Part<'_> {
    match (key.as_i64(), key.as_str()) {
        (Some(number), _) => Part::Number(number),
        (_, Some(text)) => Part::Text(text),
        _ => Part::Bytes(key.as_slice().unwrap_or_default()),
    }
}

pub fn from_part(key: OwnedPart) -> Value {
    match key {
        OwnedPart::Text(text) => text.into(),
        OwnedPart::Number(number) => number.into(),
        OwnedPart::Bytes(bytes) => bytes.into(),
    }
}

pub fn read_object(mut bytes: &[u8]) -> Result<Row> {
    match rmpv::decode::read_value(&mut bytes) {
        Ok(Value::Map(fields)) if bytes.is_empty() => Ok(fields),
        _ => fail!("What is saved there is not an object."),
    }
}

pub fn write_object(fields: Row) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(256);
    rmpv::encode::write_value(&mut bytes, &fields.into())?;
    Ok(bytes)
}

/// What fits into the same field.
const fn sort(value: &Value) -> &'static str {
    match value {
        Value::Nil => "null",
        Value::Boolean(_) => "true or false",
        Value::Integer(_) | Value::F32(_) | Value::F64(_) => "a number",
        Value::String(_) => "text",
        Value::Binary(_) | Value::Ext(..) => "bytes",
        Value::Array(_) => "a list",
        Value::Map(_) => "an object",
    }
}

/// Gives a field another value of the same sort. `null` always fits.
pub fn replace(name: &str, now: &mut Value, new: Value) -> Result<()> {
    match (sort(now), sort(&new)) {
        ("null", _) | (_, "null") => {}
        (now, new) if now == new => {}
        ("bytes", _) => fail!("{name} is bytes, which cannot be changed here."),
        ("text", _) => fail!(
            "{name} is text, so {} does not fit without quotes.",
            cell(&new)
        ),
        (now, _) => fail!("{name} is {now}, so {} does not fit.", cell(&new)),
    }
    // A fraction stays one, because that is what programs expect there.
    let is_fraction = matches!(now, Value::F32(_) | Value::F64(_));
    let fraction = new.as_f64().filter(|_| is_fraction);
    *now = fraction.map_or(new, Value::from);
    Ok(())
}

/// A terminal would do what control characters say, so they are written in another way.
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        let _ = match c {
            '\n' | '\r' | '\t' => write!(escaped, "{}", c.escape_default()),
            _ if c.is_control() => write!(escaped, "\\u{:04x}", u32::from(c)),
            _ => escaped.write_char(c),
        };
    }
    escaped
}

/// Text, and what only text can say in JSON: bytes, and numbers that are none.
fn as_text(value: &Value) -> Option<String> {
    let bytes = match value {
        Value::String(text) if text.is_str() => return text.as_str().map(str::to_owned),
        Value::String(text) => text.as_bytes(),
        Value::Binary(bytes) | Value::Ext(_, bytes) => bytes,
        Value::F32(_) | Value::F64(_) => {
            let number = value.as_f64().filter(|number| !number.is_finite());
            return number.map(|number| number.to_string());
        }
        _ => return None,
    };
    let mut hex = String::with_capacity(2 + 2 * bytes.len());
    hex.push_str("0x");
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    Some(hex)
}

/// A value for people.
pub fn show(value: &Value) -> String {
    let text = as_text(value).map(|text| escape(&text));
    text.unwrap_or_else(|| json(value))
}

/// A value for a table, where only the beginning of long ones is shown.
pub fn cell(value: &Value) -> String {
    let text = show(value);
    match text.chars().nth(WIDEST) {
        None => text,
        Some(_) => text.chars().take(WIDEST - 1).chain(['…']).collect(),
    }
}

/// A value for programs, complete and in one line.
pub fn json(value: &Value) -> String {
    // JSON allows some control characters in a text.
    let quoted = |text| escape(&JsonValue::String(text).to_string());
    match value {
        Value::Nil => "null".to_owned(),
        Value::F32(number) if number.is_finite() => format!("{number:?}"),
        Value::F64(number) if number.is_finite() => format!("{number:?}"),
        Value::Array(values) => {
            let values: Vec<_> = values.iter().map(json).collect();
            format!("[{}]", values.join(", "))
        }
        Value::Map(fields) => {
            let field = |(name, value): &(Value, Value)| {
                let name = as_text(name).unwrap_or_else(|| json(name));
                format!("{}: {}", quoted(name), json(value))
            };
            let fields: Vec<_> = fields.iter().map(field).collect();
            format!("{{{}}}", fields.join(", "))
        }
        value => as_text(value).map_or_else(|| value.to_string(), quoted),
    }
}
