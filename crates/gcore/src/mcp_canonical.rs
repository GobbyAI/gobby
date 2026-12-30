//! Canonicalization of the public call_tool wrapper input.

use std::fmt;

use serde_json::{Map, Value, json};

/// Why a wrapper input does not canonicalize: `CallToolWrapperAmbiguityError` and
/// `CallToolWrapperInputError` of `_call_tool_wrapper.py`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WrapperRefusal {
    /// Both `arguments` and `args` were given at `field`.
    Ambiguous { field: String },
    /// `field` held `raw`, which does not decode to a JSON object.
    Input { field: String, raw: Value },
}

impl fmt::Display for WrapperRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ambiguous { field } => write!(
                formatter,
                "Ambiguous call_tool input in '{field}': both 'arguments' and 'args' were provided; pass exactly one."
            ),
            Self::Input { field, raw } => {
                let raw = raw.as_str().map_or_else(|| raw.to_string(), str::to_owned);
                write!(
                    formatter,
                    "Invalid JSON in '{field}' parameter: {}",
                    raw.chars().take(200).collect::<String>()
                )
            }
        }
    }
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.is_empty())
}

fn ambiguity(field: &str) -> WrapperRefusal {
    WrapperRefusal::Ambiguous {
        field: field.to_owned(),
    }
}

fn named_character(name: &str) -> Option<char> {
    let character = unicode_names2::character(name)?;
    if let Some(canonical) = unicode_names2::name(character) {
        let canonical = canonical.to_string();
        // CPython's algorithmic names are case-sensitive. CJK hex names also
        // accept a leading zero when the suffix still fits in five digits.
        if canonical.starts_with("CJK UNIFIED IDEOGRAPH-") {
            let suffix = name.strip_prefix("CJK UNIFIED IDEOGRAPH-")?;
            return ((4..=5).contains(&suffix.len())
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'A'..=b'F')))
            .then_some(character);
        }
        if canonical.starts_with("HANGUL SYLLABLE ") {
            return (canonical == name).then_some(character);
        }
        if canonical.eq_ignore_ascii_case(name) {
            return Some(character);
        }
    }
    let aliases: Value =
        serde_json::from_str(include_str!("../contracts/unicode_name_aliases.v16.json")).ok()?;
    (aliases["aliases"][name.to_ascii_uppercase()].as_u64()? == u64::from(character as u32))
        .then_some(character)
}

/// Python's unicode_escape codec first encodes a str as UTF-8, then treats
/// unescaped bytes as Latin-1. Only the last, legacy parsing attempt uses it.
fn legacy_decode(raw: &str) -> Option<String> {
    let mut bytes = raw.bytes().peekable();
    let mut decoded = String::new();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            decoded.push(char::from(byte));
            continue;
        }
        let escaped = bytes.next()?;
        match escaped {
            b'\n' => {}
            b'\\' | b'\'' | b'"' => decoded.push(char::from(escaped)),
            b'a' => decoded.push('\u{7}'),
            b'b' => decoded.push('\u{8}'),
            b'f' => decoded.push('\u{c}'),
            b'n' => decoded.push('\n'),
            b'r' => decoded.push('\r'),
            b't' => decoded.push('\t'),
            b'v' => decoded.push('\u{b}'),
            b'0'..=b'7' => {
                let mut value = u32::from(escaped - b'0');
                for _ in 0..2 {
                    if let Some(digit @ b'0'..=b'7') = bytes.peek().copied() {
                        bytes.next();
                        value = value * 8 + u32::from(digit - b'0');
                    } else {
                        break;
                    }
                }
                decoded.push(char::from_u32(value)?);
            }
            b'x' | b'u' | b'U' => {
                let count = match escaped {
                    b'x' => 2,
                    b'u' => 4,
                    _ => 8,
                };
                let mut value = 0_u32;
                for _ in 0..count {
                    value = value.checked_mul(16)? + char::from(bytes.next()?).to_digit(16)?;
                }
                decoded.push(char::from_u32(value)?);
            }
            b'N' => {
                if bytes.next()? != b'{' {
                    return None;
                }
                let mut name = String::new();
                loop {
                    match bytes.next()? {
                        b'}' => break,
                        byte => name.push(char::from(byte)),
                    }
                }
                decoded.push(named_character(&name)?);
            }
            _ => {
                decoded.push('\\');
                decoded.push(char::from(escaped));
            }
        }
    }
    Some(decoded)
}

/// Read a tool argument object using its JSON spelling or the legacy escaped spellings.
/// The reader returns `None` for any spelling the caller cannot interpret as an object.
pub fn coerce_string_arguments<T>(raw: &str, mut read: impl FnMut(&str) -> Option<T>) -> Option<T> {
    if let Some(arguments) = read(raw) {
        return Some(arguments);
    }
    if !raw.contains("\\\"") {
        return None;
    }
    read(&raw.replace("\\\"", "\"")).or_else(|| legacy_decode(raw).as_deref().and_then(read))
}

fn coerce(value: &Value, field: &str) -> Result<Value, WrapperRefusal> {
    if value.is_null() || value.is_object() {
        return Ok(value.clone());
    }
    if let Some(raw) = value.as_str()
        && let Some(arguments) = coerce_string_arguments(raw, |json| {
            serde_json::from_str::<Map<String, Value>>(json).ok()
        })
    {
        return Ok(Value::Object(arguments));
    }
    Err(WrapperRefusal::Input {
        field: field.to_owned(),
        raw: value.clone(),
    })
}

/// Return the canonical routing context and target arguments.
pub fn canonicalize(input: &Value) -> Result<Value, String> {
    canonicalize_wrapper(input).map_err(|refusal| refusal.to_string())
}

/// [`canonicalize`], refusing with the field and the value that failed.
pub fn canonicalize_wrapper(input: &Value) -> Result<Value, WrapperRefusal> {
    if !input["arguments"].is_null() && !input["args"].is_null() {
        return Err(ambiguity("arguments,args"));
    }
    let field = if input["arguments"].is_null() {
        "args"
    } else {
        "arguments"
    };
    let complete_route =
        text(&input["server_name"]).is_some() && text(&input["tool_name"]).is_some();
    let mut arguments = match coerce(&input[field], field) {
        Ok(arguments) => arguments,
        Err(_) if complete_route => input[field].clone(),
        Err(error) => return Err(error),
    };
    let server = text(&input["server_name"]).or_else(|| text(&arguments["server_name"]));
    let tool = text(&input["tool_name"]).or_else(|| text(&arguments["tool_name"]));
    let nested_route = !complete_route
        && (text(&input["server_name"]).is_none() && text(&arguments["server_name"]).is_some()
            || text(&input["tool_name"]).is_none() && text(&arguments["tool_name"]).is_some());
    let nested_intent =
        nested_route && text(&input["intent"]).is_none() && text(&arguments["intent"]).is_some();
    let mut canonical = json!({
        "server_name":server, "tool_name":tool,
        "session_id":text(&input["session_id"]),
        "project_id":text(&input["project_id"]).or_else(|| nested_route.then(|| text(&arguments["project_id"])).flatten()),
        "intent":text(&input["intent"]).or_else(|| nested_route.then(|| text(&arguments["intent"])).flatten()),
    });
    if nested_route && arguments.is_object() {
        if !arguments["arguments"].is_null() && !arguments["args"].is_null() {
            return Err(ambiguity(&format!("{field}.arguments,{field}.args")));
        }
        let nested_field = ["arguments", "args"]
            .into_iter()
            .find(|key| !arguments[*key].is_null())
            .or_else(|| {
                ["arguments", "args"]
                    .into_iter()
                    .find(|key| arguments.get(*key).is_some())
            });
        if let Some(nested_field) = nested_field {
            let nested = &arguments[nested_field];
            arguments = if nested.is_null() {
                json!({})
            } else if nested.is_string() {
                coerce(nested, &format!("{field}.{nested_field}"))?
            } else {
                nested.clone()
            };
        } else if let Some(object) = arguments.as_object_mut() {
            for key in ["server_name", "tool_name", "project_id"] {
                object.remove(key);
            }
            if nested_intent {
                object.remove("intent");
            }
        }
    }
    canonical["arguments"] = arguments;
    Ok(canonical)
}
