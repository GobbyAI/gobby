//! Response decoding, as httpx `aiter_bytes`: the size cap counts decoded bytes.
//!
//! Only gzip and deflate are offered and decoded. Any other coding, a corrupt or truncated
//! stream or a failed checksum is a terminal decode failure, so an encoded body never
//! reaches a caller as if it were the response.

use std::io::{self, Write};

use flate2::write::GzDecoder;
use flate2::{Decompress, FlushDecompress, Status};
use reqwest::header::{CONTENT_ENCODING, HeaderMap};

/// The Accept-Encoding every request offers, replacing any caller value.
pub(super) const ACCEPTED: &str = "gzip, deflate";

/// Decoded bytes produced per inflate step, so the cap is checked as output grows.
const INFLATE_STEP: usize = 16 * 1024;

pub(super) enum DecodeError {
    TooLarge,
    Invalid,
}

/// Decodes one response body incrementally into at most `limit` bytes.
pub(super) enum Decoder {
    Identity(Capped),
    /// A coding before enough bytes arrived to start it: one for gzip, two for deflate,
    /// which decide zlib framing or raw deflate. An encoded body with no bytes is empty,
    /// as httpx's flush returns it.
    Pending(Capped, Coding, Vec<u8>),
    Gzip(GzDecoder<Capped>),
    Inflate(Inflate),
}

pub(super) enum Coding {
    Gzip,
    Deflate,
}

impl Decoder {
    /// Selects the decoder for the response's Content-Encoding; `identity` entries are
    /// ignored and anything but a single gzip or deflate coding is refused.
    pub(super) fn new(headers: &HeaderMap, limit: usize) -> Result<Self, DecodeError> {
        let mut codings = Vec::new();
        for value in headers.get_all(CONTENT_ENCODING) {
            let value = value.to_str().map_err(|_| DecodeError::Invalid)?;
            codings.extend(
                value
                    .split(',')
                    .map(|coding| coding.trim().to_ascii_lowercase())
                    .filter(|coding| !coding.is_empty() && coding != "identity"),
            );
        }
        let sink = Capped::new(limit);
        match codings.as_slice() {
            [] => Ok(Self::Identity(sink)),
            [coding] if coding == "gzip" => Ok(Self::Pending(sink, Coding::Gzip, Vec::new())),
            [coding] if coding == "deflate" => Ok(Self::Pending(sink, Coding::Deflate, Vec::new())),
            _ => Err(DecodeError::Invalid),
        }
    }

    pub(super) fn write(&mut self, chunk: &[u8]) -> Result<(), DecodeError> {
        match self {
            Self::Identity(sink) => sink.accept(chunk),
            Self::Gzip(decoder) => feed_gzip(decoder, chunk),
            Self::Inflate(inflate) => inflate.write(chunk),
            Self::Pending(sink, coding, pending) => {
                pending.extend_from_slice(chunk);
                let needed = match coding {
                    Coding::Gzip => 1,
                    Coding::Deflate => 2,
                };
                if pending.len() < needed {
                    return Ok(());
                }
                let pending = std::mem::take(pending);
                let sink = std::mem::replace(sink, Capped::new(0));
                *self = match coding {
                    Coding::Gzip => Self::Gzip(GzDecoder::new(sink)),
                    Coding::Deflate => {
                        Self::Inflate(Inflate::new(sink, zlib_header(pending[0], pending[1])))
                    }
                };
                self.write(&pending)
            }
        }
    }

    /// Ends the stream, verifying its end and any trailer, and returns the decoded body.
    pub(super) fn finish(self) -> Result<Vec<u8>, DecodeError> {
        match self {
            Self::Identity(sink) => Ok(sink.body),
            Self::Pending(sink, _, pending) if pending.is_empty() => Ok(sink.body),
            Self::Pending(..) => Err(DecodeError::Invalid),
            Self::Gzip(decoder) => finish_gzip(decoder),
            Self::Inflate(inflate) => inflate.finish(),
        }
    }
}

/// Collects decoded bytes and refuses any write that would pass the limit, so a decoder
/// holds at most one internal buffer beyond it.
pub(super) struct Capped {
    body: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl Capped {
    fn new(limit: usize) -> Self {
        Self {
            body: Vec::new(),
            limit,
            exceeded: false,
        }
    }

    fn accept(&mut self, data: &[u8]) -> Result<(), DecodeError> {
        if self.body.len().saturating_add(data.len()) > self.limit {
            self.exceeded = true;
            return Err(DecodeError::TooLarge);
        }
        self.body.extend_from_slice(data);
        Ok(())
    }

    /// A sink refusal is too large; any other decoder error is a corrupt stream.
    fn classify(&self) -> DecodeError {
        if self.exceeded {
            DecodeError::TooLarge
        } else {
            DecodeError::Invalid
        }
    }
}

impl Write for Capped {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.accept(data)
            .map(|()| data.len())
            .map_err(|_| io::Error::other("decoded webhook body exceeds its limit"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Feeds a gzip chunk, ignoring bytes after the member's end as zlib's `unused_data` does.
fn feed_gzip(decoder: &mut GzDecoder<Capped>, mut chunk: &[u8]) -> Result<(), DecodeError> {
    while !chunk.is_empty() {
        match decoder.write(chunk) {
            Ok(0) => break,
            Ok(written) => chunk = &chunk[written..],
            Err(_) => return Err(decoder.get_ref().classify()),
        }
    }
    Ok(())
}

/// Flushes buffered output through the cap, then checks the 8-byte trailer, which a
/// truncated member lacks.
fn finish_gzip(mut decoder: GzDecoder<Capped>) -> Result<Vec<u8>, DecodeError> {
    if decoder.try_finish().is_err() {
        return Err(decoder.get_ref().classify());
    }
    decoder
        .finish()
        .map(|sink| sink.body)
        .map_err(|_| DecodeError::Invalid)
}

/// Deflate, zlib-framed or raw, with an explicit end-of-stream check: flate2's write
/// decoders finish a truncated deflate stream without error.
pub(super) struct Inflate {
    state: Decompress,
    sink: Capped,
    ended: bool,
}

impl Inflate {
    fn new(sink: Capped, zlib: bool) -> Self {
        Self {
            state: Decompress::new(zlib),
            sink,
            ended: false,
        }
    }

    /// Inflates a chunk through the cap; bytes after the stream's end are ignored, as
    /// zlib's `unused_data` is.
    fn write(&mut self, mut chunk: &[u8]) -> Result<(), DecodeError> {
        let mut out = Vec::with_capacity(INFLATE_STEP);
        while !self.ended {
            out.clear();
            let before = self.state.total_in();
            let status = self
                .state
                .decompress_vec(chunk, &mut out, FlushDecompress::None)
                .map_err(|_| DecodeError::Invalid)?;
            let consumed = usize::try_from(self.state.total_in() - before)
                .map_err(|_| DecodeError::Invalid)?;
            chunk = &chunk[consumed..];
            self.sink.accept(&out)?;
            self.ended = matches!(status, Status::StreamEnd);
            // A full step may leave output pending, so only a partial one ends the chunk.
            if chunk.is_empty() && out.len() < out.capacity() {
                break;
            }
            if consumed == 0 && out.is_empty() {
                return Err(DecodeError::Invalid);
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>, DecodeError> {
        if self.ended {
            Ok(self.sink.body)
        } else {
            Err(DecodeError::Invalid)
        }
    }
}

/// RFC 1950 header check, as httpx falls back to raw deflate when zlib framing fails.
fn zlib_header(cmf: u8, flg: u8) -> bool {
    cmf & 0x0f == 8 && cmf >> 4 <= 7 && (u16::from(cmf) << 8 | u16::from(flg)) % 31 == 0
}

#[cfg(test)]
#[path = "decode/tests.rs"]
mod tests;
