use std::io::{self, BufRead, BufReader, Read};

use flate2::{Decompress, FlushDecompress, Status};
use gobby_core::domain_error::DomainError;
use rawzip::CompressionMethod;

use super::{Member, invalid};
use crate::local::BINARY_SAMPLE_BYTES;

pub(super) enum Output {
    Bytes(Vec<u8>),
    Binary,
    TooLarge,
}

pub(super) fn decode(
    source: impl Read,
    member: &Member,
    limit: usize,
    probe_binary: bool,
    remaining_decoded: &mut Option<usize>,
) -> Result<Output, DomainError> {
    let expected = member.wayfinder.uncompressed_size_hint();
    let compressed = member.wayfinder.compressed_size_hint();
    let mut output = |reader: &mut dyn Read| {
        read_output(reader, expected, limit, probe_binary, remaining_decoded)
    };
    let (bytes, consumed) = match member.method {
        CompressionMethod::STORE => {
            let mut source = source.take(compressed);
            let bytes = output(&mut source)?;
            (bytes, compressed - source.limit())
        }
        CompressionMethod::DEFLATE => {
            let mut reader = Deflate {
                source: BufReader::new(source),
                decoder: Decompress::new(false),
                finished: false,
            };
            let bytes = output(&mut reader)?;
            (bytes, reader.decoder.total_in())
        }
        CompressionMethod::BZIP2 => {
            let mut reader = bzip2::bufread::BzDecoder::new(BufReader::new(source));
            let bytes = output(&mut reader)?;
            (bytes, reader.total_in())
        }
        CompressionMethod::LZMA => {
            let mut source = source.take(compressed);
            let mut header = [0u8; 9];
            source.read_exact(&mut header).map_err(stream_error)?;
            if header[2..4] != [5, 0] {
                return Err(invalid("Invalid ZIP LZMA properties"));
            }
            let mut dict = [0; 4];
            dict.copy_from_slice(&header[5..9]);
            // A back reference can only refer to bytes we have decoded.
            let dict = u32::from_le_bytes(dict).min(limit as u32 + 1);
            let has_end_marker = member.flags.bits() & 2 != 0;
            let size = if has_end_marker { u64::MAX } else { expected };
            let mut reader =
                lzma_rust2::LzmaReader::new_with_props(source, size, header[4], dict, None)
                    .map_err(stream_error)?;
            reader.set_relaxed_end_condition(false);
            let bytes = output(&mut reader)?;
            let (source, remaining) = reader.into_parts();
            (bytes, compressed - source.limit() - remaining.len() as u64)
        }
        CompressionMethod::ZSTD => {
            let mut reader = ruzstd::decoding::StreamingDecoder::new(source)
                .map_err(|_| invalid("Invalid ZIP compressed stream"))?;
            let bytes = output(&mut reader)?;
            if matches!(bytes, Output::Bytes(_))
                && (!reader.decoder.is_finished()
                    || reader
                        .decoder
                        .get_checksum_from_data()
                        .is_some_and(|crc| reader.decoder.get_calculated_checksum() != Some(crc)))
            {
                return Err(invalid("Invalid ZIP Zstandard frame"));
            }
            (bytes, reader.decoder.bytes_read_from_source())
        }
        _ => return Err(invalid("Unsupported ZIP compression method")),
    };
    if let Output::Bytes(ref bytes) = bytes {
        if consumed != compressed || bytes.len() as u64 != expected {
            return Err(invalid("ZIP member size does not match directory"));
        }
        if crc32fast::hash(bytes) != member.crc {
            return Err(invalid("ZIP member checksum does not match directory"));
        }
    }
    Ok(bytes)
}

fn read_output(
    reader: &mut dyn Read,
    expected: u64,
    limit: usize,
    probe_binary: bool,
    remaining_decoded: &mut Option<usize>,
) -> Result<Output, DomainError> {
    // Read one byte beyond the tighter ceiling to distinguish exact fits from overflow.
    let bound = expected
        .min(limit as u64)
        .min(remaining_decoded.map_or(u64::MAX, |remaining| remaining as u64))
        .saturating_add(1);
    let mut reader = reader.take(bound);
    let mut bytes = Vec::new();
    let binary = if probe_binary {
        (&mut reader)
            .take(BINARY_SAMPLE_BYTES as u64)
            .read_to_end(&mut bytes)
            .map_err(stream_error)?;
        bytes.contains(&0) && bytes.len() as u64 <= expected
    } else {
        false
    };
    if !binary {
        reader.read_to_end(&mut bytes).map_err(stream_error)?;
    }
    if let Some(remaining) = remaining_decoded {
        *remaining = remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| invalid("ZIP load-all exceeds the decoded output limit"))?;
    }
    if binary {
        return Ok(Output::Binary);
    }
    if bytes.len() > limit && expected > limit as u64 {
        return Ok(Output::TooLarge);
    }
    Ok(Output::Bytes(bytes))
}

fn stream_error(_: io::Error) -> DomainError {
    invalid("Invalid ZIP compressed stream")
}

// Require the deflate end marker even when a truncated stream emits the advertised bytes.
struct Deflate<R> {
    source: R,
    decoder: Decompress,
    finished: bool,
}

impl<R: BufRead> Read for Deflate<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        while !self.finished && !output.is_empty() {
            let input = self.source.fill_buf()?;
            let before_in = self.decoder.total_in();
            let before_out = self.decoder.total_out();
            let status = self
                .decoder
                .decompress(input, output, FlushDecompress::None)
                .map_err(io::Error::other)?;
            let consumed = (self.decoder.total_in() - before_in) as usize;
            let produced = (self.decoder.total_out() - before_out) as usize;
            self.source.consume(consumed);
            self.finished = status == Status::StreamEnd;
            if self.finished || produced != 0 {
                return Ok(produced);
            }
            if consumed == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
        }
        Ok(0)
    }
}
