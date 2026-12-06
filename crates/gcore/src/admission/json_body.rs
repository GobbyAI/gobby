//! The body rules R20 applies to a confined caller's request, shared by the hub's class B
//! confinement and the node-side checker: the JSON media type, the body decoded as
//! `json.loads` decodes bytes, and a parse that keeps every repeated member it displaces.

use std::fmt;

use serde::Deserializer;
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

use super::selectors::selectors_match;

/// Python's `str.isspace` over the latin-1 range a decoded header can hold.
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python's no-argument `str.strip`.
pub fn py_strip(text: &str) -> &str {
    text.trim_matches(is_py_space)
}

/// Whether a `Content-Type` header value, read as latin-1, names an application media type
/// whose subtype is `json` or ends in `+json`. The media type is `email.message.Message`'s:
/// the part before the first `;`, stripped and lowercased, read as `text/plain` unless it
/// holds exactly one `/`.
pub fn json_media_type(content_type: &[u8]) -> bool {
    let value: String = content_type.iter().map(|&byte| char::from(byte)).collect();
    let ctype = py_strip(value.split(';').next().unwrap_or_default()).to_lowercase();
    match ctype.split_once('/') {
        Some((main, sub)) if !sub.contains('/') => {
            main == "application" && (sub == "json" || sub.ends_with("+json"))
        }
        _ => false,
    }
}

/// The body decoded as `json.loads` decodes bytes: the encoding is detected from a byte
/// order mark or the pattern of zero bytes, as `json.detect_encoding` does. A decoded text
/// that still starts with a byte order mark is refused by the parser, as `json.loads`
/// refuses it.
pub fn json_text(body: &[u8]) -> Option<String> {
    const UTF32_BE: &[u8] = &[0, 0, 0xfe, 0xff];
    const UTF32_LE: &[u8] = &[0xff, 0xfe, 0, 0];
    if let Some(rest) = body.strip_prefix(UTF32_BE) {
        return utf32(rest, u32::from_be_bytes);
    }
    if let Some(rest) = body.strip_prefix(UTF32_LE) {
        return utf32(rest, u32::from_le_bytes);
    }
    if let Some(rest) = body.strip_prefix(&[0xfe, 0xff]) {
        return utf16(rest, u16::from_be_bytes);
    }
    if let Some(rest) = body.strip_prefix(&[0xff, 0xfe]) {
        return utf16(rest, u16::from_le_bytes);
    }
    if let Some(rest) = body.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8(rest.to_vec()).ok();
    }
    match body {
        [0, second, ..] if body.len() >= 4 && *second != 0 => utf16(body, u16::from_be_bytes),
        [0, ..] if body.len() >= 4 => utf32(body, u32::from_be_bytes),
        [_, 0, third, fourth, ..] if *third != 0 || *fourth != 0 => utf16(body, u16::from_le_bytes),
        [_, 0, _, _, ..] => utf32(body, u32::from_le_bytes),
        [0, _] => utf16(body, u16::from_be_bytes),
        [_, 0] => utf16(body, u16::from_le_bytes),
        _ => String::from_utf8(body.to_vec()).ok(),
    }
}

fn utf16(bytes: &[u8], read: fn([u8; 2]) -> u16) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let (pairs, _) = bytes.as_chunks::<2>();
    let units = pairs.iter().map(|&pair| read(pair));
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()
}

fn utf32(bytes: &[u8], read: fn([u8; 4]) -> u32) -> Option<String> {
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let (quads, _) = bytes.as_chunks::<4>();
    quads
        .iter()
        .map(|&quad| char::from_u32(read(quad)))
        .collect()
}

/// A JSON text parsed as `json.loads` parses it, where a repeated object member keeps its
/// last value, together with every member a later repeat displaced, at any depth. A
/// selector check over both sees every occurrence, so a repeat cannot hide a conflict.
#[derive(Debug)]
pub struct RepeatedJson {
    /// The parsed value, last member wins.
    pub value: Value,
    /// Each displaced member, as a one-member object.
    displaced: Vec<Value>,
}

impl RepeatedJson {
    /// Parses `text`, or `None` when it is not a JSON text.
    pub fn parse(text: &str) -> Option<Self> {
        let mut displaced = Vec::new();
        let mut deserializer = serde_json::Deserializer::from_str(text);
        let value = Collect(&mut displaced)
            .deserialize(&mut deserializer)
            .ok()?;
        deserializer.end().ok()?;
        Some(Self { value, displaced })
    }

    /// [`selectors_match`] over the value and over every displaced member: each project and
    /// session selector, in every occurrence, must equal the claim.
    pub fn selectors_match(&self, project_id: &str, session_id: Option<&str>) -> bool {
        selectors_match(&self.value, project_id, session_id)
            && self
                .displaced
                .iter()
                .all(|member| selectors_match(member, project_id, session_id))
    }
}

/// Deserializes a [`Value`], pushing each displaced repeated member into the vector.
struct Collect<'a>(&'a mut Vec<Value>);

impl<'de> DeserializeSeed<'de> for Collect<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Collect<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Value, E> {
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("a number that is not finite"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(Collect(&mut *self.0))? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut members = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value_seed(Collect(&mut *self.0))?;
            if let Some(earlier) = members.insert(key.clone(), value) {
                let mut member = Map::new();
                member.insert(key, earlier);
                self.0.push(Value::Object(member));
            }
        }
        Ok(Value::Object(members))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{RepeatedJson, json_media_type};

    #[test]
    fn json_media_types_are_application_json_and_plus_json() {
        for admitted in [
            &b"application/json"[..],
            b"Application/JSON; charset=utf-8",
            b" application/vnd.api+json ",
        ] {
            assert!(json_media_type(admitted), "{admitted:?}");
        }
        for refused in [
            &b""[..],
            b"text/plain",
            b"application/x-www-form-urlencoded",
            b"text/json",
            b"application/json/extra",
        ] {
            assert!(!json_media_type(refused), "{refused:?}");
        }
    }

    #[test]
    fn a_repeated_member_keeps_the_last_value_and_records_the_earlier_one() {
        let parsed = RepeatedJson::parse(r#"{"a": {"session_id": "s-2"}, "a": 1, "b": [1.5]}"#)
            .expect("a JSON text");
        assert_eq!(parsed.value, json!({"a": 1, "b": [1.5]}));
        assert!(!parsed.selectors_match("p-1", Some("s-1")));
        assert!(parsed.selectors_match("p-1", Some("s-2")));
    }

    #[test]
    fn a_text_that_is_not_one_json_value_does_not_parse() {
        for text in ["", "{", r#"{"a": 1} {"b": 2}"#, "NaN"] {
            assert!(RepeatedJson::parse(text).is_none(), "{text}");
        }
    }
}
