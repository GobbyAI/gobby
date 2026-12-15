//! Incremental multipart framing shared by native upload routes.
//!
//! Each route owns field selection, part limits, and storage through its consumer.

use std::collections::HashMap;

/// Bounds on the transport metadata retained by the reader.
pub struct MultipartLimits {
    /// Maximum boundary length, in bytes.
    pub boundary_bytes: usize,
    /// Maximum number of header lines in a part.
    pub headers: usize,
    /// Maximum length of one header line, excluding CRLF.
    pub header_bytes: usize,
}

/// Request framing failures and errors returned by the consuming route.
#[derive(Debug)]
pub enum MultipartError<E> {
    /// The Content-Type did not carry a boundary parameter.
    MissingBoundary,
    /// A part did not carry a Content-Disposition name parameter.
    MissingName,
    /// The framing was invalid or exceeded the route's metadata limits.
    Invalid,
    /// The route refused a part or could not store its data.
    Consumer(E),
}

/// Metadata for the next part, with disposition parameters already decoded.
pub struct PartHeaders {
    /// Multipart field name.
    pub name: String,
    /// Submitted filename if this part is a file.
    pub filename: Option<String>,
    /// First Content-Type header on the part.
    pub content_type: Option<String>,
    /// Whether text fields should use UTF-8 with a Latin-1 fallback.
    pub utf8: bool,
}

/// Route-owned handling for named, incrementally delivered parts.
pub trait MultipartConsumer {
    /// Error type for route policy and I/O failures.
    type Error;

    /// Start a new part. Apply field-count or filename policy here.
    fn begin(&mut self, headers: PartHeaders) -> Result<(), Self::Error>;
    /// Accept confirmed part bytes. Enforce byte limits before storing them.
    fn write(&mut self, bytes: &[u8]) -> Result<(), Self::Error>;
    /// Finish a part after a complete following boundary.
    fn end(&mut self) -> Result<(), Self::Error>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    /// A body that begins with a line break is skipped up to its first `-`.
    Preamble,
    Boundary,
    Headers,
    Data,
    /// Everything after the closing boundary is ignored.
    End,
}

/// A multipart reader that retains only pending framing and delivers part data incrementally.
pub struct MultipartReader<C> {
    delimiter: Vec<u8>,
    utf8: bool,
    limits: MultipartLimits,
    consumer: C,
    state: State,
    buffer: Vec<u8>,
    at: usize,
    headers: usize,
    disposition: Vec<u8>,
    content_type: Option<Vec<u8>>,
}

impl<C: MultipartConsumer> MultipartReader<C> {
    /// Start with the parameters from the request's multipart Content-Type.
    pub fn new(
        parameters: &HashMap<Vec<u8>, Vec<u8>>,
        limits: MultipartLimits,
        consumer: C,
    ) -> Result<Self, MultipartError<C::Error>> {
        let boundary = parameters
            .get(&b"boundary"[..])
            .ok_or(MultipartError::MissingBoundary)?;
        if boundary.len() > limits.boundary_bytes {
            return Err(MultipartError::Invalid);
        }
        let utf8 = parameters.get(&b"charset"[..]).is_none_or(|charset| {
            let charset = charset.to_ascii_lowercase();
            matches!(charset.as_slice(), b"utf-8" | b"utf8" | b"utf_8")
        });
        Ok(Self {
            delimiter: [b"\r\n--", boundary.as_slice()].concat(),
            utf8,
            limits,
            consumer,
            state: State::Start,
            buffer: Vec::new(),
            at: 0,
            headers: 0,
            disposition: Vec::new(),
            content_type: None,
        })
    }

    /// Consume the next body chunk. A route refusal stops parsing immediately.
    pub fn push(&mut self, data: &[u8]) -> Result<(), MultipartError<C::Error>> {
        // Bound the copied input even when the transport yields one large frame.
        for window in data.chunks(8192) {
            self.buffer.extend_from_slice(window);
            while self.step()? {}
            self.buffer.drain(..self.at);
            self.at = 0;
        }
        Ok(())
    }

    /// Return the consumer when the body ends, without completing a partial part.
    pub fn into_consumer(self) -> C {
        self.consumer
    }

    fn step(&mut self) -> Result<bool, MultipartError<C::Error>> {
        match self.state {
            State::Start => {
                let Some(first) = self.buffer.get(self.at) else {
                    return Ok(false);
                };
                self.state = if matches!(first, b'\r' | b'\n') {
                    State::Preamble
                } else {
                    State::Boundary
                };
                Ok(true)
            }
            State::Preamble => {
                let rest = &self.buffer[self.at..];
                let hyphen = rest.iter().position(|&byte| byte == b'-');
                self.at += hyphen.unwrap_or(rest.len());
                if hyphen.is_some() {
                    self.state = State::Boundary;
                }
                Ok(hyphen.is_some())
            }
            State::Boundary => self.opening_boundary(),
            State::Headers => self.header_line(),
            State::Data => self.part_data(),
            State::End => {
                self.at = self.buffer.len();
                Ok(false)
            }
        }
    }

    fn opening_boundary(&mut self) -> Result<bool, MultipartError<C::Error>> {
        let opening = &self.delimiter[2..];
        let rest = &self.buffer[self.at..];
        let seen = rest.len().min(opening.len());
        if rest[..seen] != opening[..seen] {
            return Err(MultipartError::Invalid);
        }
        let after = &rest[seen..rest.len().min(opening.len() + 2)];
        self.state = match after {
            b"\r\n" => State::Headers,
            b"--" => State::End,
            b"" | b"\r" | b"-" => return Ok(false),
            _ => return Err(MultipartError::Invalid),
        };
        self.at += seen + 2;
        Ok(true)
    }

    fn header_line(&mut self) -> Result<bool, MultipartError<C::Error>> {
        let rest = &self.buffer[self.at..];
        match rest {
            [] | [b'\r'] => return Ok(false),
            [b'\r', b'\n', ..] => {
                self.at += 2;
                self.begin_part()?;
                self.state = State::Data;
                return Ok(true);
            }
            [b'\r', ..] => return Err(MultipartError::Invalid),
            _ => {}
        }
        if self.headers == self.limits.headers {
            return Err(MultipartError::Invalid);
        }
        let colon = rest.iter().position(|&byte| byte == b':');
        let name = &rest[..colon.unwrap_or(rest.len())];
        if name.is_empty() || !name.iter().all(|&byte| is_token(byte)) {
            return Err(MultipartError::Invalid);
        }
        let end = rest.iter().position(|&byte| byte == b'\r');
        if end.unwrap_or(rest.len()) > self.limits.header_bytes {
            return Err(MultipartError::Invalid);
        }
        // A token holds no CR, so a line that ends has its colon.
        let (Some(colon), Some(end)) = (colon, end) else {
            return Ok(false);
        };
        match rest.get(end + 1) {
            None => return Ok(false),
            Some(b'\n') => {}
            Some(_) => return Err(MultipartError::Invalid),
        }
        let value = &rest[colon + 1..end];
        let spaces = value.iter().take_while(|&&byte| byte == b' ').count();
        let value = value[spaces..].to_vec();
        if name.eq_ignore_ascii_case(b"content-disposition") {
            self.disposition = value;
        } else if name.eq_ignore_ascii_case(b"content-type") {
            // Starlette reads a repeated header's first value.
            self.content_type.get_or_insert(value);
        }
        self.headers += 1;
        self.at += end + 2;
        Ok(true)
    }

    /// Opens the part its headers describe.
    fn begin_part(&mut self) -> Result<(), MultipartError<C::Error>> {
        self.headers = 0;
        let (_, parameters) = options(&std::mem::take(&mut self.disposition));
        let name = parameters
            .get(&b"name"[..])
            .ok_or(MultipartError::MissingName)?;
        let filename = parameters
            .get(&b"filename"[..])
            .map(|value| decode(value, self.utf8));
        let content_type = self.content_type.take().map(|value| decode(&value, false));
        self.consumer
            .begin(PartHeaders {
                name: decode(name, self.utf8),
                filename,
                content_type,
                utf8: self.utf8,
            })
            .map_err(MultipartError::Consumer)
    }
    fn part_data(&mut self) -> Result<bool, MultipartError<C::Error>> {
        let rest = &self.buffer[self.at..];
        let length = self.delimiter.len();
        let Some(found) = find(rest, &self.delimiter) else {
            // The end may hold the start of a delimiter. Only its first byte is a CR.
            let tail = rest.len().saturating_sub(length - 1);
            let data = rest[tail..]
                .iter()
                .rposition(|&byte| byte == b'\r')
                .map(|cr| tail + cr)
                .filter(|&cr| self.delimiter.starts_with(&rest[cr..]))
                .unwrap_or(rest.len());
            self.consumer
                .write(&rest[..data])
                .map_err(MultipartError::Consumer)?;
            self.at += data;
            return Ok(false);
        };
        let after = &rest[found + length..rest.len().min(found + length + 2)];
        let next = match after {
            b"\r\n" => State::Headers,
            b"--" => State::End,
            b"" | b"\r" | b"-" => {
                self.consumer
                    .write(&rest[..found])
                    .map_err(MultipartError::Consumer)?;
                self.at += found;
                return Ok(false);
            }
            // The delimiter's bytes were data.
            _ => {
                self.consumer
                    .write(&rest[..found + length])
                    .map_err(MultipartError::Consumer)?;
                self.at += found + length;
                return Ok(true);
            }
        };
        self.consumer
            .write(&rest[..found])
            .map_err(MultipartError::Consumer)?;
        self.at += found + length + 2;
        self.state = next;
        self.consumer.end().map_err(MultipartError::Consumer)?;
        Ok(true)
    }
}

/// Where a delimiter beginning with CR starts in the buffered input.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let mut from = 0;
    while let Some(cr) = haystack[from..].iter().position(|&byte| byte == b'\r') {
        from += cr;
        if haystack[from..].starts_with(needle) {
            return Some(from);
        }
        from += 1;
    }
    None
}

fn is_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// The text of a form value: UTF-8 when the form declares it, and Latin-1 otherwise or when the
/// bytes are not UTF-8.
pub fn decode(bytes: &[u8], utf8: bool) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) if utf8 => text.to_owned(),
        _ => bytes.iter().copied().map(char::from).collect(),
    }
}

/// A header's value and its parameters, as python-multipart's `parse_options_header` reads them.
/// The value is lowercased only when it has no parameters. An RFC 2231 parameter is ignored.
pub fn options(header: &[u8]) -> (Vec<u8>, HashMap<Vec<u8>, Vec<u8>>) {
    if !header.contains(&b';') {
        return (header.trim_ascii().to_ascii_lowercase(), HashMap::new());
    }
    let mut segments = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (index, &byte) in header.iter().enumerate() {
        if byte == b'"' && !header[..index].ends_with(b"\\") {
            quoted = !quoted;
        } else if byte == b';' && !quoted {
            segments.push(header[start..index].trim_ascii());
            start = index + 1;
        }
    }
    segments.push(header[start..].trim_ascii());

    let mut parameters = HashMap::new();
    for segment in &segments[1..] {
        let (key, value) = match segment.iter().position(|&byte| byte == b'=') {
            Some(equals) => (
                segment[..equals].trim_ascii().to_ascii_lowercase(),
                segment[equals + 1..].trim_ascii(),
            ),
            None => (segment.to_vec(), &b""[..]),
        };
        if key.contains(&b'*') {
            continue;
        }
        let mut value = match value {
            [b'"', inner @ .., b'"'] => unescape(&unescape(inner, b'\\'), b'"'),
            _ => value.to_vec(),
        };
        // Internet Explorer sent a file's full path.
        let full_path = value.get(1..3) == Some(b":\\") || value.starts_with(b"\\\\");
        if key == b"filename" && full_path {
            value = value
                .rsplit(|&byte| byte == b'\\')
                .next()
                .unwrap_or_default()
                .to_vec();
        }
        parameters.insert(key, value);
    }
    (segments[0].to_vec(), parameters)
}

/// `value` with each backslash before `escaped` removed.
fn unescape(value: &[u8], escaped: u8) -> Vec<u8> {
    let mut plain = Vec::with_capacity(value.len());
    let mut rest = value;
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'\\' && tail.first() == Some(&escaped) {
            plain.push(escaped);
            rest = &tail[1..];
        } else {
            plain.push(byte);
            rest = tail;
        }
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &[u8] = b"--b\r\nContent-Disposition: form-data; name=file\r\n\r\n";

    struct BoundedPart {
        limit: usize,
        received: usize,
        completed: usize,
    }

    impl MultipartConsumer for BoundedPart {
        type Error = usize;

        fn begin(&mut self, headers: PartHeaders) -> Result<(), Self::Error> {
            assert_eq!(headers.name, "file");
            Ok(())
        }

        fn write(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
            if bytes.len() > self.limit - self.received {
                return Err(self.limit + 1);
            }
            self.received += bytes.len();
            Ok(())
        }

        fn end(&mut self) -> Result<(), Self::Error> {
            self.completed += 1;
            Ok(())
        }
    }

    fn reader(limit: usize) -> MultipartReader<BoundedPart> {
        let (_, parameters) = options(b"multipart/form-data; boundary=b");
        MultipartReader::new(
            &parameters,
            MultipartLimits {
                boundary_bytes: 16,
                headers: 2,
                header_bytes: 128,
            },
            BoundedPart {
                limit,
                received: 0,
                completed: 0,
            },
        )
        .unwrap()
    }

    #[test]
    fn a_route_limit_accepts_exact_bytes_and_refuses_the_first_excess() {
        let mut exact = reader(3);
        exact.push(HEAD).unwrap();
        exact.push(b"abc\r\n--b--").unwrap();
        assert_eq!(exact.into_consumer().completed, 1);

        let mut excess = reader(3);
        excess.push(HEAD).unwrap();
        excess.push(b"abc").unwrap();
        assert!(matches!(
            excess.push(b"d\r\n--b--"),
            Err(MultipartError::Consumer(4))
        ));
        let consumer = excess.into_consumer();
        assert_eq!(consumer.received, 3);
        assert_eq!(consumer.completed, 0);
    }

    #[test]
    fn a_large_frame_does_not_grow_framing_storage_with_the_body() {
        let size = 1024 * 1024;
        let mut reader = reader(size);
        reader.push(HEAD).unwrap();
        reader.push(&vec![b'x'; size]).unwrap();
        assert!(reader.buffer.capacity() < size);
        reader.push(b"\r\n--b--").unwrap();
        let consumer = reader.into_consumer();
        assert_eq!(consumer.received, size);
        assert_eq!(consumer.completed, 1);
    }

    #[test]
    fn an_unfinished_header_is_bounded_before_any_part_data() {
        let mut reader = reader(3);
        reader.push(b"--b\r\nContent-Disposition: ").unwrap();
        assert!(matches!(
            reader.push(&[b'x'; 129]),
            Err(MultipartError::Invalid)
        ));
        let consumer = reader.into_consumer();
        assert_eq!(consumer.received, 0);
        assert_eq!(consumer.completed, 0);
    }
}
