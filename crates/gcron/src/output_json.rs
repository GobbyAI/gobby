use std::io::{self, BufRead, BufReader, Read};

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

#[cfg(unix)]
mod detail;
#[cfg(unix)]
pub(super) use detail::{ShellJsonResult, shell_json_result};

const SIGNAL_KEYS: &[&[u8]] = &[b"ok", b"success", b"status"];
const DETAIL_KEYS: &[&[u8]] = &[b"error", b"message"];
const FAILURE_STATUSES: &[&[u8]] = &[b"failed", b"failure", b"error", b"cancelled", b"canceled"];
const MATCH_LEN: usize = longest_match();
// CPython's default decimal integer conversion bound, measured through the cron oracle.
const PYTHON_INT_MAX_STR_DIGITS: u64 = 4_300;
const INTEGER_LIMIT_SIGNAL: &str = "Python decimal integer conversion limit";

const fn longest_match() -> usize {
    let lists = [SIGNAL_KEYS, DETAIL_KEYS, FAILURE_STATUSES];
    let mut longest = 0;
    let mut list = 0;
    while list < lists.len() {
        let mut word = 0;
        while word < lists[list].len() {
            let len = lists[list][word].len();
            if len > longest {
                longest = len;
            }
            word += 1;
        }
        list += 1;
    }
    longest
}

#[derive(Clone, Copy)]
pub(super) struct ValueSpan {
    pub start: u64,
    pub end: u64,
}

enum JsonOutcome {
    Text,
    ReportedFailure([Option<ValueSpan>; DETAIL_KEYS.len()]),
    IntegerLimitExceeded(u64),
}

fn classify(stream: impl Read) -> io::Result<JsonOutcome> {
    let mut input = ClassificationReader::new(stream);
    let mut json = serde_json::Deserializer::from_reader(&mut input);
    match Validate::deserialize(&mut json).and_then(|_| json.end()) {
        Ok(()) if input.failed.into_iter().any(|failed| failed) => {
            Ok(JsonOutcome::ReportedFailure(input.details))
        }
        Err(error) if error.is_data() && error.to_string().starts_with(INTEGER_LIMIT_SIGNAL) => {
            let digits = input
                .long_integer
                .ok_or_else(|| io::Error::other("integer limit signal did not identify a token"))?;
            Ok(JsonOutcome::IntegerLimitExceeded(digits))
        }
        Err(error) if error.is_io() => Err(error.into()),
        _ => Ok(JsonOutcome::Text),
    }
}

#[cfg(test)]
fn indicates_failure(stream: impl Read) -> io::Result<bool> {
    classify(stream).map(|outcome| matches!(outcome, JsonOutcome::ReportedFailure(_)))
}

// Use the ordinary serde_json map and sequence visitors so its default nesting guard applies.
// The reader shortens string tokens before serde sees them. No JSON values are retained here.
struct Validate;

impl<'de> Deserialize<'de> for Validate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for Validate {
    type Value = Self;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E: de::Error>(self, number: u64) -> Result<Self, E> {
        if number == 1 {
            Err(E::custom(INTEGER_LIMIT_SIGNAL))
        } else {
            Ok(self)
        }
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self, A::Error> {
        while sequence.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        while map.next_entry::<String, Self>()?.is_some() {}
        Ok(self)
    }
}

#[derive(Clone, Copy)]
enum Position {
    Key,
    Colon(Option<Field>),
    Value(Option<Field>),
    Rest,
}

#[derive(Clone, Copy)]
enum Field {
    Signal(usize),
    Detail(usize),
}

#[derive(Clone, Copy)]
enum StringPurpose {
    Key,
    Status(usize),
    Ignore,
}

#[derive(Clone, Copy)]
enum Escape {
    Plain,
    Slash,
    Unicode { remaining: u8, value: u16 },
}

struct Quoted {
    purpose: StringPurpose,
    escape: Escape,
    bytes: [u8; MATCH_LEN],
    len: usize,
}

impl Quoted {
    fn new(purpose: StringPurpose) -> Self {
        Self {
            purpose,
            escape: Escape::Plain,
            bytes: [0; MATCH_LEN],
            len: 0,
        }
    }

    fn push(&mut self, byte: u8) -> Option<bool> {
        match self.escape {
            Escape::Plain => match byte {
                b'"' => return Some(true),
                b'\\' => self.escape = Escape::Slash,
                0..=0x1f => return None,
                other => self.retain(u16::from(other)),
            },
            Escape::Slash => {
                self.escape = Escape::Plain;
                match byte {
                    b'u' => {
                        self.escape = Escape::Unicode {
                            remaining: 4,
                            value: 0,
                        }
                    }
                    // Every simple escape is outside the ASCII key and status sets.
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.retain(u16::MAX),
                    _ => return None,
                }
            }
            Escape::Unicode { remaining, value } => {
                let digit = char::from(byte).to_digit(16)? as u16;
                let value = (value << 4) | digit;
                if remaining == 1 {
                    self.escape = Escape::Plain;
                    self.retain(value);
                } else {
                    self.escape = Escape::Unicode {
                        remaining: remaining - 1,
                        value,
                    };
                }
            }
        }
        Some(false)
    }

    fn retain(&mut self, value: u16) {
        if matches!(self.purpose, StringPurpose::Ignore) || self.len > self.bytes.len() {
            return;
        }
        if value <= u16::from(u8::MAX)
            && let Some(byte) = self.bytes.get_mut(self.len)
        {
            *byte = value as u8;
            self.len += 1;
        } else {
            self.len = self.bytes.len() + 1;
        }
    }

    fn matched(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }
}

enum Section {
    Leading,
    Object(usize),
    Trailing,
    Done,
}

struct ClassificationReader<R> {
    source: BufReader<R>,
    section: Section,
    position: Position,
    replacement: &'static [u8],
    failed: [bool; SIGNAL_KEYS.len()],
    offset: u64,
    details: [Option<ValueSpan>; DETAIL_KEYS.len()],
    active_detail: Option<usize>,
    long_integer: Option<u64>,
}

impl<R: Read> ClassificationReader<R> {
    fn new(stream: R) -> Self {
        Self {
            source: BufReader::new(stream),
            section: Section::Leading,
            position: Position::Key,
            replacement: &[],
            failed: [false; SIGNAL_KEYS.len()],
            offset: 0,
            details: [None; DETAIL_KEYS.len()],
            active_detail: None,
            long_integer: None,
        }
    }

    fn peek_byte(&mut self) -> io::Result<Option<u8>> {
        loop {
            match self.source.fill_buf() {
                Ok(bytes) => return Ok(bytes.first().copied()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn raw_byte(&mut self) -> io::Result<Option<u8>> {
        let byte = self.peek_byte()?;
        if byte.is_some() {
            self.consume_byte();
        }
        Ok(byte)
    }

    fn consume_byte(&mut self) {
        self.source.consume(1);
        self.offset += 1;
    }

    fn first_non_whitespace(&mut self) -> io::Result<Option<u8>> {
        while let Some(first) = self.raw_byte()? {
            let width = match first {
                0..=0x7f => 1,
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => return Ok(Some(b'!')),
            };
            let mut bytes = [first; 4];
            for slot in &mut bytes[1..width] {
                let Some(next) = self.raw_byte()? else {
                    return Ok(Some(b'!'));
                };
                *slot = next;
            }
            let whitespace = std::str::from_utf8(&bytes[..width]).is_ok_and(|value| {
                value
                    .chars()
                    .all(|ch| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
            });
            if !whitespace {
                return Ok(Some(first));
            }
        }
        Ok(None)
    }

    fn nonfinite(&mut self, suffix: &[u8]) -> io::Result<u8> {
        for &expected in suffix {
            if self.raw_byte()? != Some(expected) {
                return Ok(b'!');
            }
        }
        // Non-finite numbers are accepted by Python and match none of the failure signals.
        self.replacement = b"ull";
        Ok(b'n')
    }

    fn digits(&mut self) -> io::Result<bool> {
        let mut consumed = false;
        while matches!(self.peek_byte()?, Some(b'0'..=b'9')) {
            self.consume_byte();
            consumed = true;
        }
        Ok(consumed)
    }

    fn project_number(&mut self, first: u8) -> io::Result<u8> {
        let start = self.offset - u64::from(first != b'-');
        let integer = if first == b'-' {
            self.raw_byte()?
        } else {
            Some(first)
        };
        match integer {
            Some(b'0') => {}
            Some(b'1'..=b'9') => {
                self.digits()?;
            }
            _ => return Ok(b'!'),
        }
        let digits = self.offset - start;
        let fractional = self.peek_byte()? == Some(b'.');
        if fractional {
            self.consume_byte();
            if !self.digits()? {
                return Ok(b'!');
            }
        }
        let exponent = matches!(self.peek_byte()?, Some(b'e' | b'E'));
        if exponent {
            self.consume_byte();
            if matches!(self.peek_byte()?, Some(b'+' | b'-')) {
                self.consume_byte();
            }
            if !self.digits()? {
                return Ok(b'!');
            }
        }
        if !fractional && !exponent && digits > PYTHON_INT_MAX_STR_DIGITS {
            // serde reports the signal only if this token is parsed as a value.
            self.long_integer = Some(digits);
            return Ok(b'1');
        }
        // No number matches an outcome signal. Validate its syntax without converting it.
        Ok(b'0')
    }

    fn match_token(&mut self, byte: u8, depth: usize) -> StringPurpose {
        if depth != 1 || matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
            return StringPurpose::Ignore;
        }
        if matches!(byte, b',' | b'}') {
            self.active_detail = None;
            if byte == b',' {
                self.position = Position::Key;
            }
            return StringPurpose::Ignore;
        }
        match std::mem::replace(&mut self.position, Position::Rest) {
            Position::Key if byte == b'"' => StringPurpose::Key,
            Position::Colon(field) if byte == b':' => {
                self.position = Position::Value(field);
                StringPurpose::Ignore
            }
            Position::Value(Some(Field::Signal(field))) => {
                let status = SIGNAL_KEYS[field] == b"status";
                self.failed[field] = !status && byte == b'f';
                if status && byte == b'"' {
                    StringPurpose::Status(field)
                } else {
                    StringPurpose::Ignore
                }
            }
            Position::Value(Some(Field::Detail(field))) => {
                let start = self.offset - 1;
                self.details[field] = Some(ValueSpan { start, end: start });
                self.active_detail = Some(field);
                StringPurpose::Ignore
            }
            _ => StringPurpose::Ignore,
        }
    }

    fn project_string(&mut self, purpose: StringPurpose) -> io::Result<u8> {
        let mut quoted = Quoted::new(purpose);
        while let Some(byte) = self.raw_byte()? {
            match quoted.push(byte) {
                Some(false) => continue,
                None => return Ok(b'!'),
                Some(true) => {}
            }
            match quoted.purpose {
                StringPurpose::Key => {
                    let signal = SIGNAL_KEYS.iter().position(|key| *key == quoted.matched());
                    let detail = DETAIL_KEYS.iter().position(|key| *key == quoted.matched());
                    self.position = Position::Colon(
                        signal
                            .map(Field::Signal)
                            .or_else(|| detail.map(Field::Detail)),
                    );
                }
                StringPurpose::Status(field) => {
                    self.failed[field] = FAILURE_STATUSES
                        .iter()
                        .any(|status| status.eq_ignore_ascii_case(quoted.matched()));
                }
                StringPurpose::Ignore => {}
            }
            self.replacement = b"\"";
            return Ok(b'"');
        }
        Ok(b'!')
    }

    fn object_byte(&mut self, depth: usize) -> io::Result<Option<u8>> {
        let Some(byte) = self.raw_byte()? else {
            return Ok(None);
        };
        let purpose = self.match_token(byte, depth);
        let projected = match byte {
            b'"' => self.project_string(purpose)?,
            b'{' | b'[' => {
                self.section = Section::Object(depth + 1);
                byte
            }
            b'}' | b']' => {
                self.section = if depth == 1 {
                    Section::Trailing
                } else {
                    Section::Object(depth - 1)
                };
                byte
            }
            b'N' => self.nonfinite(b"aN")?,
            b'I' => self.nonfinite(b"nfinity")?,
            b'-' if self.peek_byte()? == Some(b'I') => self.nonfinite(b"Infinity")?,
            b'-' | b'0'..=b'9' => self.project_number(byte)?,
            _ => byte,
        };
        if !matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
            && let Some(field) = self.active_detail
            && let Some(span) = &mut self.details[field]
        {
            span.end = self.offset;
        }
        Ok(Some(projected))
    }

    fn next(&mut self) -> io::Result<Option<u8>> {
        if let Some((&byte, rest)) = self.replacement.split_first() {
            self.replacement = rest;
            return Ok(Some(byte));
        }
        match self.section {
            Section::Leading => {
                if self.first_non_whitespace()? == Some(b'{') {
                    self.section = Section::Object(1);
                    Ok(Some(b'{'))
                } else {
                    self.section = Section::Done;
                    Ok(None)
                }
            }
            Section::Object(depth) => self.object_byte(depth),
            Section::Trailing => {
                self.section = Section::Done;
                self.first_non_whitespace().map(|byte| byte.map(|_| b'!'))
            }
            Section::Done => Ok(None),
        }
    }
}

impl<R: Read> Read for ClassificationReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some(slot) = buffer.first_mut() else {
            return Ok(0);
        };
        let Some(byte) = self.next()? else {
            return Ok(0);
        };
        *slot = byte;
        Ok(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INLINE_BUDGET: usize = 1_048_576;

    #[test]
    fn oversized_json_can_report_failure() -> io::Result<()> {
        let output = format!(
            r#"{{"padding":"{}","ok":false}}"#,
            "x".repeat(INLINE_BUDGET)
        );
        assert!(indicates_failure(output.as_bytes())?);
        Ok(())
    }

    #[test]
    fn oversized_non_json_stays_successful_text() -> io::Result<()> {
        let output = "x".repeat(INLINE_BUDGET + 1);
        assert!(!indicates_failure(output.as_bytes())?);
        Ok(())
    }

    #[test]
    fn bytes_after_oversized_json_make_the_whole_stream_text() -> io::Result<()> {
        let output = format!(
            r#"{{"ok":false,"padding":"{}"}} suffix"#,
            "x".repeat(INLINE_BUDGET)
        );
        assert!(!indicates_failure(output.as_bytes())?);
        Ok(())
    }

    #[test]
    fn oversized_json_follows_python_for_nonfinite_values_and_whitespace() -> io::Result<()> {
        let padding = "x".repeat(INLINE_BUDGET);
        for value in ["NaN", "Infinity", "-Infinity"] {
            let output = format!(
                "\u{2003}\t{{\"large\":\"{padding}\",\"number\":{value},\"ok\":false}}\n\u{2003}"
            );
            assert!(
                indicates_failure(output.as_bytes())?,
                "Python accepts {value} and outer whitespace"
            );
        }
        Ok(())
    }

    #[test]
    fn oversized_json_uses_the_last_duplicate_key() -> io::Result<()> {
        let padding = "x".repeat(INLINE_BUDGET);
        let failed = format!(r#"{{"ok":true,"padding":"{padding}","ok":false}}"#);
        let completed = format!(r#"{{"ok":false,"padding":"{padding}","ok":true}}"#);
        assert!(indicates_failure(failed.as_bytes())?);
        assert!(!indicates_failure(completed.as_bytes())?);
        Ok(())
    }

    #[test]
    fn unmatchably_large_keys_and_status_values_still_allow_classification() -> io::Result<()> {
        let huge = "x".repeat(INLINE_BUDGET);
        let output = format!(r#"{{"{huge}":false,"status":"{huge}","\u006f\u006b":false}}"#);
        assert!(indicates_failure(output.as_bytes())?);
        Ok(())
    }

    #[test]
    fn oversized_json_matches_only_top_level_failure_signals() -> io::Result<()> {
        let huge = "x".repeat(INLINE_BUDGET);
        for flags in [
            r#""success":false"#,
            r#""status":"Error""#,
            r#""status":"Canceled""#,
        ] {
            let output = format!(r#"{{"padding":"{huge}",{flags}}}"#);
            assert!(indicates_failure(output.as_bytes())?, "{flags}");
        }
        for fields in [
            r#""ok":0"#,
            r#""ok":null"#,
            r#""ok":"false""#,
            r#""inner":{"ok":false}"#,
            r#""status":"error ""#,
        ] {
            let output = format!(r#"{{"padding":"{huge}",{fields}}}"#);
            assert!(!indicates_failure(output.as_bytes())?, "{fields}");
        }
        Ok(())
    }

    #[test]
    fn invalid_utf8_in_a_json_string_does_not_hide_a_failure() -> io::Result<()> {
        let mut output = Vec::from(br#"{"padding":""#.as_slice());
        output.extend(std::iter::repeat_n(b'x', INLINE_BUDGET));
        output.push(0xff);
        output.extend_from_slice(br#"","ok":false}"#);
        assert!(indicates_failure(output.as_slice())?);
        Ok(())
    }

    #[test]
    fn an_io_failure_behind_a_failure_signal_stays_an_error() {
        struct BrokenOutput;
        impl Read for BrokenOutput {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("fixture read failed"))
            }
        }

        let result = indicates_failure(br#"{"ok":false,"#.as_slice().chain(BrokenOutput));
        assert_eq!(
            result.expect_err("read error must propagate").to_string(),
            "fixture read failed"
        );
    }

    #[test]
    fn arrays_and_objects_use_the_default_serde_nesting_guard() -> io::Result<()> {
        for (open, close) in [("[", "]"), (r#"{"key":"#, "}")] {
            for padding in ["", &"x".repeat(INLINE_BUDGET)] {
                for nesting in [126, 127] {
                    let output = format!(
                        r#"{{"padding":"{padding}","ok":false,"nested":{}0{}}}"#,
                        open.repeat(nesting),
                        close.repeat(nesting),
                    );
                    assert_eq!(indicates_failure(output.as_bytes())?, nesting == 126);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn float_overflow_does_not_hide_an_unrelated_failure_signal() -> io::Result<()> {
        for padding in ["", &"x".repeat(INLINE_BUDGET)] {
            for number in ["1e400", "-1e400"] {
                let output = format!(r#"{{"metric":{number},"ok":false,"pad":"{padding}"}}"#);
                assert!(indicates_failure(output.as_bytes())?, "{number}");
                let output = format!(r#"{{"ok":{number},"success":{number},"pad":"{padding}"}}"#);
                assert!(!indicates_failure(output.as_bytes())?, "{number}");
            }
        }
        Ok(())
    }

    #[test]
    fn invalid_json_number_syntax_keeps_the_output_text() -> io::Result<()> {
        for number in [
            "01",
            "-01",
            "1.",
            "-.1",
            "1e",
            "1e+",
            "1e--1",
            "1e400garbage",
        ] {
            let output = format!(r#"{{"metric":{number},"ok":false}}"#);
            assert!(!indicates_failure(output.as_bytes())?, "{number}");
        }
        Ok(())
    }
}
