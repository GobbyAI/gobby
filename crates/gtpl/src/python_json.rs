//! Where and why Python's `json.loads` refuses a text, as its `JSONDecodeError` reports it
//! (CPython 3.14 `Modules/_json.c` and `json/decoder.py`).

/// The container nesting followed before giving up, serde_json's own limit.
const DEPTH: usize = 128;

/// A `JSONDecodeError`: `msg` and `pos`, the position counted in characters.
pub(crate) struct DecodeError {
    pub(crate) message: &'static str,
    pub(crate) position: usize,
}

/// The index after what was read, or the error; `None` is nesting past [`DEPTH`].
type Scan = Result<usize, Option<DecodeError>>;

/// Python's error for a text serde_json refused. `None` when Python reads the text (`NaN`,
/// an infinity, a lone surrogate escape, a number past `f64`) or it nests past [`DEPTH`].
pub(crate) fn decode_error(text: &str) -> Option<DecodeError> {
    Text(text.chars().collect()).document().err().flatten()
}

fn refuse(message: &'static str, position: usize) -> Scan {
    Err(Some(DecodeError { message, position }))
}

struct Text(Vec<char>);

impl Text {
    fn at(&self, index: usize) -> Option<char> {
        self.0.get(index).copied()
    }

    fn skip(&self, mut index: usize, wanted: fn(&char) -> bool) -> usize {
        while self.0.get(index).is_some_and(wanted) {
            index += 1;
        }
        index
    }

    fn blank(&self, index: usize) -> usize {
        self.skip(index, |c| matches!(c, ' ' | '\t' | '\n' | '\r'))
    }

    fn digits(&self, index: usize) -> usize {
        self.skip(index, char::is_ascii_digit)
    }

    fn document(&self) -> Scan {
        let end = self.blank(self.value(self.blank(0), 0)?);
        if end == self.0.len() {
            Ok(end)
        } else {
            refuse("Extra data", end)
        }
    }

    fn value(&self, start: usize, depth: usize) -> Scan {
        match self.at(start) {
            Some('"') => self.string(start),
            Some('{') => self.container(
                start,
                '}',
                "Illegal trailing comma before end of object",
                depth,
            ),
            Some('[') => self.container(
                start,
                ']',
                "Illegal trailing comma before end of array",
                depth,
            ),
            _ => match self.word(start).or_else(|| self.number(start)) {
                Some(end) => Ok(end),
                None => refuse("Expecting value", start),
            },
        }
    }

    fn container(&self, open: usize, close: char, trailing: &'static str, depth: usize) -> Scan {
        if depth == DEPTH {
            return Err(None);
        }
        let mut index = self.blank(open + 1);
        if self.at(index) == Some(close) {
            return Ok(index + 1);
        }
        loop {
            if close == '}' {
                index = self.key(index)?;
            }
            let comma = self.blank(self.value(index, depth + 1)?);
            match self.at(comma) {
                Some(c) if c == close => return Ok(comma + 1),
                Some(',') => {}
                _ => return refuse("Expecting ',' delimiter", comma),
            }
            index = self.blank(comma + 1);
            if self.at(index) == Some(close) {
                return refuse(trailing, comma);
            }
        }
    }

    /// An object key and its colon, to the start of the value.
    fn key(&self, start: usize) -> Scan {
        if self.at(start) != Some('"') {
            return refuse("Expecting property name enclosed in double quotes", start);
        }
        let colon = self.blank(self.string(start)?);
        if self.at(colon) != Some(':') {
            return refuse("Expecting ':' delimiter", colon);
        }
        Ok(self.blank(colon + 1))
    }

    fn string(&self, open: usize) -> Scan {
        let mut index = open + 1;
        loop {
            match self.at(index) {
                None => return refuse("Unterminated string starting at", open),
                Some('"') => return Ok(index + 1),
                Some('\\') => index = self.escape(open, index)?,
                Some('\0'..='\u{1f}') => return refuse("Invalid control character at", index),
                Some(_) => index += 1,
            }
        }
    }

    fn escape(&self, open: usize, slash: usize) -> Scan {
        match self.at(slash + 1) {
            None => refuse("Unterminated string starting at", open),
            Some('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') => Ok(slash + 2),
            Some('u') => {
                let end = slash + 6;
                // Python wants a character after the four digits before it reads them.
                match self.0.get(slash + 2..end) {
                    Some(digits)
                        if end < self.0.len() && digits.iter().all(char::is_ascii_hexdigit) =>
                    {
                        Ok(end)
                    }
                    _ => refuse("Invalid \\uXXXX escape", slash + 1),
                }
            }
            Some(_) => refuse("Invalid \\escape", slash),
        }
    }

    /// The end of a constant `json.loads` knows, the three beyond JSON included.
    fn word(&self, start: usize) -> Option<usize> {
        ["null", "true", "false", "NaN", "Infinity", "-Infinity"]
            .into_iter()
            .find(|word| {
                word.chars()
                    .enumerate()
                    .all(|(offset, c)| self.at(start + offset) == Some(c))
            })
            .map(|word| start + word.len())
    }

    /// The end of the longest number at `start`: a point or an exponent without digits is
    /// left unread.
    fn number(&self, start: usize) -> Option<usize> {
        let first = start + usize::from(self.at(start) == Some('-'));
        let mut end = match self.at(first)? {
            '0' => first + 1,
            '1'..='9' => self.digits(first),
            _ => return None,
        };
        if self.at(end) == Some('.') {
            let fraction = self.digits(end + 1);
            if fraction > end + 1 {
                end = fraction;
            }
        }
        if matches!(self.at(end), Some('e' | 'E')) {
            let power = end + 1 + usize::from(matches!(self.at(end + 1), Some('+' | '-')));
            let exponent = self.digits(power);
            if exponent > power {
                end = exponent;
            }
        }
        Some(end)
    }
}
