use super::*;
use crate::sentence::{Sentence, parse};

/// What is saved for `insert x a = ...`.
fn read(value: &str) -> Result<Value> {
    match parse(&format!("insert x a = {value}"), "")? {
        Sentence::Insert(_, fields, None) => fields[0].1.value(),
        other => panic!("{other:?}"),
    }
}

fn key(value: &str, ty: KeyType) -> Result<Value> {
    let name = "id".into();
    match parse(&format!("insert x a = {value}"), "")? {
        Sentence::Insert(_, fields, None) => fields[0].1.key(&KeyField { name, ty }),
        other => panic!("{other:?}"),
    }
}

fn map(fields: Vec<(&str, Value)>) -> Value {
    let owned = fields.into_iter().map(|(name, value)| (name.into(), value));
    Value::Map(owned.collect())
}

#[test]
fn a_value_is_json_if_it_can_be() {
    let list = |values: &[i64]| Value::Array(values.iter().map(|value| (*value).into()).collect());
    for (text, expected) in [
        ("50", 50.into()),
        ("-5", (-5).into()),
        ("1.5", 1.5.into()),
        ("1.0", 1.0.into()),
        ("-0.0", (-0.0).into()),
        ("1e300", 1e300.into()),
        ("0.1", 0.1.into()),
        // Reading this one a bit less exactly gives another number.
        (
            "2.2250738585072014e-308",
            2.225_073_858_507_201_4e-308.into(),
        ),
        ("9223372036854775807", i64::MAX.into()),
        ("-9223372036854775808", i64::MIN.into()),
        ("18446744073709551615", u64::MAX.into()),
        ("true", true.into()),
        ("false", false.into()),
        ("null", Value::Nil),
        ("[]", list(&[])),
        ("[1, 2]", list(&[1, 2])),
        (
            "{\"city\": \"Dublin\"}",
            map(vec![("city", "Dublin".into())]),
        ),
        (
            "{\"z\": [null], \"a\": {}}",
            map(vec![
                ("z", Value::Array(vec![Value::Nil])),
                ("a", map(vec![])),
            ]),
        ),
        ("01234", "01234".into()),
        ("cheap", "cheap".into()),
        ("2026-12-29", "2026-12-29".into()),
        ("True", "True".into()),
        ("+5", "+5".into()),
        (".5", ".5".into()),
        ("NaN", "NaN".into()),
        ("0x0aff", "0x0aff".into()),
        ("\"50\"", "50".into()),
        ("'true'", "true".into()),
        ("'[1, 2]'", "[1, 2]".into()),
        ("''", "".into()),
    ] {
        assert_eq!(read(text).unwrap(), expected, "{text}");
    }
    for (text, number) in [
        ("18446744073709551616", "18446744073709551616"),
        ("-9223372036854775809", "-9223372036854775809"),
        ("1e999", "1e+999"),
        ("[{\"a\": 99999999999999999999}]", "99999999999999999999"),
    ] {
        let expected = format!("{number} does not fit in 64 bits. In quotes, it is text.");
        assert_eq!(read(text).unwrap_err().to_string(), expected);
    }
}

#[test]
fn a_key_gets_the_type_of_its_collection() {
    for text in [
        "5",
        "01234",
        "true",
        "null",
        "99999999999999999999",
        "[1, 2]",
        "0x01",
    ] {
        assert_eq!(key(text, KeyType::Text).unwrap(), text.into());
        assert_eq!(
            key(&format!("'{text}'"), KeyType::Text).unwrap(),
            text.into()
        );
    }
    for (text, number) in [
        ("5", 5),
        ("'5'", 5),
        ("-5", -5),
        ("007", 7),
        ("-9223372036854775808", i64::MIN),
    ] {
        assert_eq!(key(text, KeyType::Number).unwrap(), number.into());
    }
    for (text, bytes) in [
        ("0x", &[][..]),
        ("0x00", &[0]),
        ("0x0aFf", &[10, 255]),
        ("'0x0a'", &[10]),
    ] {
        assert_eq!(key(text, KeyType::Bytes).unwrap(), bytes.into());
    }
    let problem = |text, ty| key(text, ty).unwrap_err().to_string();
    for text in ["cheap", "1.5", "1e3", "true", "9223372036854775808", "0x01"] {
        let expected = format!("id is a whole number, so {text} does not fit.");
        assert_eq!(problem(text, KeyType::Number), expected);
    }
    for text in ["cheap", "5", "0x1", "0x123", "0xgg", "0x+1", "0X01", "0xé"] {
        let expected = format!("id is bytes like 0x0aff, so {text} does not fit.");
        assert_eq!(problem(text, KeyType::Bytes), expected);
    }
}

#[test]
fn a_new_value_needs_the_same_sort() {
    let list = Value::Array(vec![1.into()]);
    let object = map(vec![("a", 1.into())]);
    let all = [
        ("true or false", Value::from(true)),
        ("a number", 5.into()),
        ("text", "a".into()),
        ("a list", list),
        ("an object", object),
    ];
    for (sort, now) in &all {
        for (other, new) in &all {
            let mut value = now.clone();
            let result = replace("x", &mut value, new.clone());
            let shown = cell(new);
            let problem = match *sort {
                _ if sort == other => String::new(),
                "text" => format!("x is text, so {shown} does not fit without quotes."),
                sort => format!("x is {sort}, so {shown} does not fit."),
            };
            assert_eq!(
                result.err().map_or_else(String::new, |e| e.to_string()),
                problem
            );
            assert_eq!(value, *if sort == other { new } else { now });
        }
        // `null` fits both ways.
        let mut value = now.clone();
        replace("x", &mut value, Value::Nil).unwrap();
        assert_eq!(value, Value::Nil);
        replace("x", &mut value, now.clone()).unwrap();
        assert_eq!(value, *now);
    }

    let whole = Value::from(5);
    for (now, new, expected) in [
        (whole.clone(), 1.5.into(), 1.5.into()),
        (whole.clone(), u64::MAX.into(), u64::MAX.into()),
        (1.5.into(), 2.into(), 2.0.into()),
        (1.5.into(), 2.5.into(), 2.5.into()),
        (Value::F32(1.5), 2.into(), Value::F64(2.0)),
    ] {
        let mut value = now;
        replace("x", &mut value, new).unwrap();
        assert_eq!(value, expected);
    }
    for mut bytes in [Value::Binary(vec![1]), Value::Ext(5, vec![1])] {
        let before = bytes.clone();
        let problem = replace("x", &mut bytes, "0x01".into())
            .unwrap_err()
            .to_string();
        assert_eq!(problem, "x is bytes, which cannot be changed here.");
        assert_eq!(bytes, before);
    }
}

#[test]
fn json_has_everything() {
    let text = r#"{"id": "a\"b\n", "z": 1, "a": -5, "x": 1.0, "y": 1e300, "n": null, "l": [true, {"é": []}], "m": {}, "u": 18446744073709551615}"#;
    let object = read(text).unwrap();
    assert_eq!(json(&object), text);
    let Value::Map(fields) = object.clone() else {
        panic!()
    };
    let bytes = write_object(fields).unwrap();
    assert_eq!(Value::Map(read_object(&bytes).unwrap()), object);

    // The same bytes are in a test of the library and in one of the Python package.
    let order = vec![
        ("user".into(), "user1".into()),
        ("order_id".into(), 17.into()),
        ("price".into(), 1000.into()),
    ];
    let expected = b"\x83\xA4user\xA5user1\xA8order_id\x11\xA5price\xCD\x03\xE8";
    assert_eq!(write_object(order).unwrap(), expected);
}

/// MessagePack has more than JSON, and a terminal understands more than text.
#[test]
fn odd_values_can_be_shown() {
    let mut not_text = Value::Nil;
    if let Ok(value) = rmpv::decode::read_value(&mut &b"\xA2a\xFF"[..]) {
        not_text = value;
    }
    for (value, table, as_json) in [
        (Value::Nil, "null", "null"),
        (Value::Binary(vec![10, 255]), "0x0aff", "\"0x0aff\""),
        (Value::Binary(vec![]), "0x", "\"0x\""),
        (Value::Ext(5, vec![1]), "0x01", "\"0x01\""),
        (not_text, "0x61ff", "\"0x61ff\""),
        (Value::F32(0.1), "0.1", "0.1"),
        (Value::F64(2.0), "2.0", "2.0"),
        (Value::F64(f64::NAN), "NaN", "\"NaN\""),
        (Value::F32(f32::NEG_INFINITY), "-inf", "\"-inf\""),
        ("a\nb\t\r".into(), r"a\nb\t\r", r#""a\nb\t\r""#),
        (
            "\x1b[2J\0\x7f\u{9b}".into(),
            r"\u001b[2J\u0000\u007f\u009b",
            r#""\u001b[2J\u0000\u007f\u009b""#,
        ),
        (
            r#"C:\new "x""#.into(),
            r#"C:\new "x""#,
            r#""C:\\new \"x\"""#,
        ),
        ("é日本🎉".into(), "é日本🎉", "\"é日本🎉\""),
        (
            Value::Map(vec![
                (1.into(), "\x1b".into()),
                (Value::Binary(vec![1]), Value::Nil),
                (Value::Array(vec!["a".into()]), true.into()),
                ("\u{9b}".into(), 1.into()),
            ]),
            r#"{"1": "\u001b", "0x01": null, "[\"a\"]"…"#,
            r#"{"1": "\u001b", "0x01": null, "[\"a\"]": true, "\u009b": 1}"#,
        ),
    ] {
        assert_eq!(cell(&value), table);
        assert_eq!(json(&value), as_json);
        serde_json::from_str::<JsonValue>(as_json).unwrap();
    }
}

#[test]
fn long_values_are_cut() {
    for c in ["a", "é", "🎉"] {
        assert_eq!(cell(&c.repeat(40).into()), c.repeat(40));
        assert_eq!(cell(&c.repeat(41).into()), c.repeat(39) + "…");
        assert_eq!(show(&c.repeat(41).into()), c.repeat(41));
    }
}

#[test]
fn only_objects_are_objects() {
    let object = b"\x81\xA2id\xA1a";
    assert_eq!(read_object(object).unwrap(), [("id".into(), "a".into())]);
    let longer = [&object[..], b"a"].concat();
    for bytes in [
        &object[..5],
        &longer,
        b"",
        b"text",
        b"\x89PNG\r\n",
        b"\x93\x01\x02\x03",
    ] {
        let problem = read_object(bytes).unwrap_err().to_string();
        assert_eq!(
            problem, "What is saved there is not an object.",
            "{bytes:?}"
        );
    }
}
