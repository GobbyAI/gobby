//! Python-compatible rule digest and unresolved template substitutions.

use std::collections::BTreeMap;
use std::fmt::Write;

use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

const DIGEST_PLACEHOLDER: &str = "{{ rule_digest }}";

/// Serialize JSON using the Python registry's recursive ordering and ASCII encoding.
pub fn canonical_rule_json(input: &str) -> Result<String, serde_json::Error> {
    // Retain serde_json's existing nesting and finite-number checks before
    // traversing raw tokens for exact decimal and string serialization.
    serde_json::from_str::<serde_json::Value>(input)?;
    let value: &RawValue = serde_json::from_str(input)?;
    let mut output = String::with_capacity(input.len());
    write_value(&mut output, value)?;
    Ok(output)
}

/// Hash the canonical bytes so YAML key order does not affect the stored digest.
pub fn compute_definition_hash(input: &str) -> Result<String, serde_json::Error> {
    let mut output = String::with_capacity(64);
    for byte in Sha256::digest(canonical_rule_json(input)?) {
        write!(output, "{byte:02x}").expect("write to String");
    }
    Ok(output)
}

/// Hash the unresolved form, then substitute without changing its whitespace or order.
pub fn resolve_sync_placeholders(input: &str) -> Result<String, serde_json::Error> {
    if !input.contains(DIGEST_PLACEHOLDER) {
        return Ok(input.to_owned());
    }
    Ok(input.replace(DIGEST_PLACEHOLDER, &compute_definition_hash(input)?))
}

fn write_value(output: &mut String, value: &RawValue) -> Result<(), serde_json::Error> {
    let source = value.get();
    // Keep integer tokens out of floating-point conversion.
    match source.as_bytes().first() {
        Some(b'n' | b't' | b'f') => output.push_str(source),
        Some(b'"') => write_string(output, &serde_json::from_str::<String>(source)?),
        Some(b'[') => {
            let values: Vec<&RawValue> = serde_json::from_str(source)?;
            output.push('[');
            for (index, value) in values.into_iter().enumerate() {
                if index != 0 {
                    output.push(',');
                }
                write_value(output, value)?;
            }
            output.push(']');
        }
        Some(b'{') => {
            let fields: BTreeMap<String, &RawValue> = serde_json::from_str(source)?;
            output.push('{');
            for (index, (key, value)) in fields.into_iter().enumerate() {
                if index != 0 {
                    output.push(',');
                }
                write_string(output, &key);
                output.push(':');
                write_value(output, value)?;
            }
            output.push('}');
        }
        _ => write_number(output, source)?,
    }
    Ok(())
}

fn write_string(output: &mut String, value: &str) {
    output.push('"');
    for character in value.chars() {
        match character {
            '"' => output.push_str(r#"\""#),
            '\\' => output.push_str(r"\\"),
            '\u{8}' => output.push_str(r"\b"),
            '\t' => output.push_str(r"\t"),
            '\n' => output.push_str(r"\n"),
            '\u{c}' => output.push_str(r"\f"),
            '\r' => output.push_str(r"\r"),
            ' '..='~' => output.push(character),
            _ => {
                for unit in character.encode_utf16(&mut [0; 2]) {
                    write!(output, r"\u{unit:04x}").expect("write to String");
                }
            }
        }
    }
    output.push('"');
}

fn write_number(output: &mut String, source: &str) -> Result<(), serde_json::Error> {
    if !source.contains(['.', 'e', 'E']) {
        output.push_str(if source == "-0" { "0" } else { source });
        return Ok(());
    }
    let number: f64 = serde_json::from_str(source)?;
    if number.is_sign_negative() {
        output.push('-');
    }
    if number == 0.0 {
        output.push_str("0.0");
        return Ok(());
    }

    // The JSON formatter chooses shortest digits with ties to even. Reformat
    // the coefficient independently to follow Python's decimal cutoffs.
    let repr = serde_json::to_string(&number.abs())?;
    let (mantissa, power) = match repr.split_once('e') {
        Some((mantissa, power)) => (mantissa, power.parse::<i32>().expect("JSON float exponent")),
        None => (repr.as_str(), 0),
    };
    let point = decimal_position(mantissa, power);
    let digits = mantissa.replace('.', "");
    let significant = digits.trim_start_matches('0');
    let leading_zeros = i32::try_from(digits.len() - significant.len()).expect("binary64 digits");
    let significant = significant.trim_end_matches('0');
    let exponent = point - leading_zeros - 1;
    if !(-4..16).contains(&exponent) {
        output.push_str(&significant[..1]);
        if significant.len() > 1 {
            output.push('.');
            output.push_str(&significant[1..]);
        }
        write!(output, "e{exponent:+03}").expect("write to String");
    } else if exponent < 0 {
        output.push_str("0.");
        output.extend((0..(-exponent - 1)).map(|_| '0'));
        output.push_str(significant);
    } else {
        let point = usize::try_from(exponent + 1).expect("nonnegative decimal position");
        if point >= significant.len() {
            output.push_str(significant);
            output.extend((significant.len()..point).map(|_| '0'));
            output.push_str(".0");
        } else {
            output.push_str(&significant[..point]);
            output.push('.');
            output.push_str(&significant[point..]);
        }
    }
    Ok(())
}

fn decimal_position(mantissa: &str, power: i32) -> i32 {
    i32::try_from(mantissa.find('.').unwrap_or(mantissa.len())).expect("binary64 digits") + power
}
