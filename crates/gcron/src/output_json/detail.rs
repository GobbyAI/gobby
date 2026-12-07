use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

use serde_json::Value;

use super::{JsonOutcome, PYTHON_INT_MAX_STR_DIGITS, classify};
use crate::executor::{python_quote, python_repr_with_strings, truthy};
use crate::output_files::{INLINE_OUTPUT, bounded_inline_text};

pub(crate) enum ShellJsonResult {
    Text,
    ReportedFailure(String),
    ParseFailure(String),
}

pub(crate) fn shell_json_result(
    mut stream: impl Read + Seek,
    output: &str,
) -> io::Result<ShellJsonResult> {
    let details = match classify(&mut stream)? {
        JsonOutcome::Text => return Ok(ShellJsonResult::Text),
        JsonOutcome::ReportedFailure(details) => details,
        JsonOutcome::IntegerLimitExceeded(digits) => {
            return Ok(ShellJsonResult::ParseFailure(format!(
                "Exceeds the limit ({PYTHON_INT_MAX_STR_DIGITS} digits) for integer string conversion: value has {digits} digits; use sys.set_int_max_str_digits() to increase the limit"
            )));
        }
    };
    for span in details.into_iter().flatten() {
        stream.seek(SeekFrom::Start(span.start))?;
        let size = span.end - span.start;
        if size > INLINE_OUTPUT as u64 {
            if oversized_truthy((&mut stream).take(size))? {
                return Ok(ShellJsonResult::ReportedFailure(output.to_owned()));
            }
            continue;
        }
        let mut raw = vec![0; size as usize];
        stream.read_exact(&mut raw)?;
        if let Some(error) = detail_text(&String::from_utf8_lossy(&raw)) {
            return Ok(ShellJsonResult::ReportedFailure(bounded_inline_text(error)));
        }
    }
    Ok(ShellJsonResult::ReportedFailure(output.to_owned()))
}

fn detail_text(text: &str) -> Option<String> {
    let value = serde_json::from_slice::<Value>(&project_detail(text)).ok()?;
    if let Value::String(tagged) = &value {
        let (_, text) = tagged.split_at(1);
        return (!text.is_empty()).then(|| text.to_owned());
    }
    truthy(&value).then(|| {
        python_repr_with_strings(&value, &|tagged| {
            let (tag, text) = tagged.split_at(1);
            if tag == "n" {
                text.to_owned()
            } else {
                python_quote(text)
            }
        })
    })
}

// The classifier has validated the grammar. Tag user strings separately from
// numbers that serde_json cannot represent without changing their value.
fn project_detail(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut projected = Vec::with_capacity(bytes.len());
    let mut offset = 0;
    while let Some(&byte) = bytes.get(offset) {
        match byte {
            b'"' => {
                let end = string_end(bytes, offset + 1);
                projected.extend_from_slice(b"\"s");
                projected.extend_from_slice(&bytes[offset + 1..end]);
                offset = end;
            }
            b'N' | b'I' | b'-' | b'0'..=b'9' => {
                let end = bytes[offset..]
                    .iter()
                    .position(|byte| {
                        matches!(byte, b',' | b']' | b'}') || byte.is_ascii_whitespace()
                    })
                    .map_or(bytes.len(), |size| offset + size);
                let token = &text[offset..end];
                if token == "-0" {
                    projected.push(b'0');
                } else if let Some(value) = special_number_text(token) {
                    projected.extend_from_slice(b"\"n");
                    projected.extend_from_slice(value.as_bytes());
                    projected.push(b'"');
                } else {
                    projected.extend_from_slice(token.as_bytes());
                }
                offset = end;
            }
            byte => {
                projected.push(byte);
                offset += 1;
            }
        }
    }
    projected
}

fn string_end(bytes: &[u8], mut offset: usize) -> usize {
    while let Some(&byte) = bytes.get(offset) {
        offset += 1;
        match byte {
            b'"' => break,
            b'\\' => offset += 1,
            _ => {}
        }
    }
    offset
}

fn special_number_text(token: &str) -> Option<&str> {
    let digits = token.strip_prefix('-').unwrap_or(token);
    if digits.bytes().all(|byte| byte.is_ascii_digit()) {
        let fits = if token.starts_with('-') {
            token.parse::<i64>().is_ok()
        } else {
            token.parse::<u64>().is_ok()
        };
        return (!fits).then_some(token);
    }
    let number = token.parse::<f64>().ok()?;
    if number.is_nan() {
        Some("nan")
    } else if number.is_infinite() {
        Some(if number.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        })
    } else {
        None
    }
}

fn oversized_truthy(value: impl Read) -> io::Result<bool> {
    let mut input = BufReader::new(value);
    let mut first = [0];
    input.read_exact(&mut first)?;
    let closing = match first[0] {
        b'[' => b']',
        b'{' => b'}',
        b'-' | b'0'..=b'9' => return oversized_number_truthy(first[0], input),
        _ => return Ok(true),
    };
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short cron output value",
            ));
        }
        if let Some(next) = available.iter().find(|byte| !byte.is_ascii_whitespace()) {
            return Ok(*next != closing);
        }
        let consumed = available.len();
        input.consume(consumed);
    }
}

fn oversized_number_truthy(first: u8, input: impl BufRead) -> io::Result<bool> {
    // The midpoint between zero and the least positive f64 is 2^-1075.
    // Its decimal form is 5^1075 * 10^-1075, with 752 significant digits.
    const MIDPOINT_DIGITS: usize = 752;
    const MIDPOINT_EXPONENT: i128 = -324;

    let mut bytes = std::iter::once(Ok(first)).chain(input.bytes());
    let mut digits = String::with_capacity(MIDPOINT_DIGITS);
    let mut sticky = false;
    let mut integer_places = 0i128;
    let mut leading_zeroes = 0i128;
    let mut fractional = false;
    for byte in bytes.by_ref() {
        let byte = byte?;
        match byte {
            b'e' | b'E' => break,
            b'-' => continue,
            b'.' => fractional = true,
            b'0'..=b'9' => {
                integer_places += i128::from(!fractional);
                if digits.is_empty() && byte == b'0' {
                    leading_zeroes += 1;
                } else if digits.len() < MIDPOINT_DIGITS {
                    digits.push(char::from(byte));
                } else {
                    sticky |= byte != b'0';
                }
            }
            _ => return Err(io::Error::other("invalid oversized cron output number")),
        }
    }
    if digits.is_empty() {
        return Ok(false);
    }

    let (sign, mut exponent) = match bytes.next().transpose()? {
        Some(b'-') => (-1, 0i128),
        Some(b'+') | None => (1, 0),
        Some(byte) => (1, i128::from(byte) - i128::from(b'0')),
    };
    for byte in bytes {
        let digit = i128::from(byte?) - i128::from(b'0');
        exponent = exponent.saturating_mul(10).saturating_add(digit);
    }
    let exponent = (integer_places - leading_zeroes - 1).saturating_add(sign * exponent);
    if exponent != MIDPOINT_EXPONENT {
        return Ok(exponent > MIDPOINT_EXPONENT);
    }
    // The midpoint has no more digits. Any discarded nonzero suffix can
    // matter only at the midpoint itself, where it moves the value above the tie.
    if sticky {
        digits.push('1');
    }
    let scale = exponent - (digits.len() as i128 - 1);
    digits.push('e');
    digits.push_str(&scale.to_string());
    digits
        .parse::<f64>()
        .map(|number| number != 0.0)
        .map_err(io::Error::other)
}
