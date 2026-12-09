use std::collections::VecDeque;
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};

use super::gzip_seek::{
    DEFAULT_BLOCK_SIZE, GzipBlockIndex, GzipReader, PositionedLine, ensure_gzip_block_index,
    load_gzip_block_index, visit_gzip_block_lines,
};
use super::index::build_index;
use super::normalize::normalize_transcript_records;
use super::parser::{CliFormat, TranscriptParser};
use super::protocol::{ParsedMessage, TranscriptRecord};
use super::render_blocks::skip_render;
use super::source::resolve_effective_source;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TranscriptCounts {
    pub raw_record_count: usize,
    pub parsed_message_count: usize,
    pub detected_source: Option<String>,
    pub unparseable: bool,
}

/// The parser for an effective source; an unknown source reads as Claude.
pub(crate) fn cli_format(source: &str) -> CliFormat {
    match source {
        "codex" => CliFormat::Codex,
        "droid" => CliFormat::Droid,
        "grok" => CliFormat::Grok,
        "agy" => CliFormat::Agy,
        _ => CliFormat::Claude,
    }
}

pub fn strict_live_counts(
    path: &Path,
    stored_source: Option<&str>,
    session_id: &str,
) -> TranscriptCounts {
    let read = || -> io::Result<TranscriptCounts> {
        let mut file = BufReader::new(File::open(path)?);
        let mut sample = Vec::new();
        let mut bytes = Vec::new();
        for _ in 0..64 {
            if !universal_line(&mut file, &mut bytes)? {
                break;
            }
            sample.push(strict_text(&bytes)?.to_owned());
        }
        let refs: Vec<_> = sample.iter().map(String::as_str).collect();
        let source = resolve_effective_source(stored_source, Some(path), &refs)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
        let index = build_index(path, cli_format(&source.effective), session_id)?;
        Ok(TranscriptCounts {
            raw_record_count: index.raw_record_count,
            parsed_message_count: index.parsed_message_count,
            detected_source: source.detected,
            unparseable: false,
        })
    };
    read().unwrap_or(TranscriptCounts {
        unparseable: true,
        ..TranscriptCounts::default()
    })
}

pub fn read_flat(
    path: &Path,
    format: CliFormat,
    session_id: &str,
    limit: usize,
) -> io::Result<Vec<Value>> {
    let mut rows = Vec::new();
    if limit == 0 {
        return Ok(rows);
    }
    let file = File::open(path)?;
    let archived = is_archive(path);
    let mut input: Box<dyn BufRead> = if archived {
        Box::new(BufReader::new(GzipReader::new(BufReader::new(file))))
    } else {
        Box::new(BufReader::new(file))
    };
    let mut parser = TranscriptParser::new(format, Some(session_id), Some(path), Utc::now);
    parser.start_positioned();
    let mut bytes = Vec::new();
    let mut line = 0;
    let mut index = 0;
    while universal_line(&mut input, &mut bytes)? {
        let text = if archived {
            String::from_utf8_lossy(&bytes)
        } else {
            strict_text(&bytes)?.into()
        };
        if format == CliFormat::Grok {
            index = line;
        }
        if let Some(event) = parser.parse_positioned_line(&text, line, None, &mut index) {
            for record in normalize_transcript_records(format, event.records) {
                if let TranscriptRecord::Message(message) = record
                    && !skip_render(&message.content_type)
                {
                    rows.push(flat_row(session_id, message));
                    if rows.len() == limit {
                        return Ok(rows);
                    }
                }
            }
        }
        line += 1;
    }
    Ok(rows)
}

fn flat_row(session_id: &str, message: ParsedMessage) -> Value {
    json!({
        "session_id": session_id, "message_index": message.index, "role": message.role,
        "content": message.content, "content_type": message.content_type, "tool_name": message.tool_name,
        "tool_input": message.tool_input, "tool_result": message.tool_result, "tool_use_id": message.tool_use_id,
        "timestamp": message.timestamp, "raw_json": message.raw_json,
    })
}

fn strict_text(bytes: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(super) fn universal_line(input: &mut impl BufRead, output: &mut Vec<u8>) -> io::Result<bool> {
    output.clear();
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            return Ok(!output.is_empty());
        }
        if let Some(end) = buffer.iter().position(|byte| matches!(byte, b'\n' | b'\r')) {
            output.extend_from_slice(&buffer[..end]);
            let carriage_return = buffer[end] == b'\r';
            input.consume(end + 1);
            if carriage_return && input.fill_buf()?.first() == Some(&b'\n') {
                input.consume(1);
            }
            output.push(b'\n');
            return Ok(true);
        }
        let count = buffer.len();
        output.extend_from_slice(buffer);
        input.consume(count);
    }
}

pub(super) fn is_archive(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "gz")
}

pub(super) enum LineSource {
    Live { size: u64 },
    Archive(GzipBlockIndex),
}

impl LineSource {
    pub(super) fn open(path: &Path) -> io::Result<(Self, Metadata)> {
        if is_archive(path) {
            let index = match load_gzip_block_index(path)? {
                Some(index) => index,
                None => ensure_gzip_block_index(path, DEFAULT_BLOCK_SIZE)?,
            };
            let metadata = path.metadata()?;
            if index.size != metadata.len()
                || i128::from(index.mtime_ns) != i128::from(super::index::mtime_ns(&metadata)?)
            {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "gzip transcript changed before reading",
                ));
            }
            Ok((Self::Archive(index), metadata))
        } else {
            let metadata = path.metadata()?;
            Ok((
                Self::Live {
                    size: metadata.len(),
                },
                metadata,
            ))
        }
    }

    pub(super) fn visit(
        &self,
        path: &Path,
        start_byte: u64,
        start_line: usize,
        mut visit: impl FnMut(PositionedLine) -> bool,
    ) -> io::Result<()> {
        let size = match self {
            Self::Archive(index) => {
                return visit_gzip_block_lines(path, index, start_byte, start_line, visit);
            }
            Self::Live { size } => *size,
        };
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(start_byte))?;
        let mut reader = BufReader::new(file.take(size.saturating_sub(start_byte)));
        let mut offset = start_byte;
        let mut line = start_line;
        let mut bytes = Vec::new();
        while reader.read_until(b'\n', &mut bytes)? > 0 {
            if !visit(PositionedLine {
                byte_offset: offset,
                raw_line_no: line,
                text: String::from_utf8_lossy(&bytes).into_owned(),
            }) {
                break;
            }
            offset += bytes.len() as u64;
            line += 1;
            bytes.clear();
        }
        Ok(())
    }
}

#[derive(Debug, Serialize)]
pub struct SummaryRecords {
    pub records: Vec<Value>,
    pub truncated: bool,
    pub partial: bool,
}

pub fn read_summary(path: &Path, max_records: usize) -> io::Result<SummaryRecords> {
    let mut file = File::open(path)?;
    let (lines, truncated) = if is_archive(path) {
        archive_tail(GzipReader::new(BufReader::new(file)), max_records)?
    } else {
        live_tail(&mut file, max_records)?
    };
    let mut result = SummaryRecords {
        records: Vec::new(),
        truncated,
        partial: false,
    };
    let last = lines.len().saturating_sub(1);
    for (index, bytes) in lines.into_iter().enumerate() {
        let partial = index == last && !bytes.ends_with(b"\n");
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(record) if record.is_object() => result.records.push(record),
            Err(_) if partial => result.partial = true,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid transcript summary record",
                ));
            }
        }
    }
    Ok(result)
}

fn nonblank(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|byte| !byte.is_ascii_whitespace() && *byte != 0x0b)
}

fn archive_tail(input: impl Read, max_records: usize) -> io::Result<(Vec<Vec<u8>>, bool)> {
    let mut reader = BufReader::new(input);
    let mut retained = VecDeque::new();
    let mut truncated = false;
    let mut bytes = Vec::new();
    while reader.read_until(b'\n', &mut bytes)? > 0 {
        if nonblank(&bytes) {
            if retained.len() == max_records {
                retained.pop_front();
                truncated = true;
            }
            if max_records > 0 {
                retained.push_back(std::mem::take(&mut bytes));
            }
        }
        bytes.clear();
    }
    Ok((retained.into(), truncated))
}

fn live_tail(file: &mut File, max_records: usize) -> io::Result<(Vec<Vec<u8>>, bool)> {
    let mut position = file.seek(SeekFrom::End(0))?;
    if max_records == 0 {
        return Ok((Vec::new(), position != 0));
    }
    let mut lines = Vec::new();
    let mut suffix = Vec::new();
    let mut chunk = vec![0; 65_536];
    while position != 0 && lines.len() <= max_records {
        let count = position.min(chunk.len() as u64) as usize;
        position -= count as u64;
        file.seek(SeekFrom::Start(position))?;
        file.read_exact(&mut chunk[..count])?;
        let mut end = count;
        for (newline, _) in chunk[..count]
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, byte)| **byte == b'\n')
        {
            let mut line = chunk[newline + 1..end].to_vec();
            line.extend(suffix.drain(..).rev());
            if nonblank(&line) {
                lines.push(line);
                if lines.len() > max_records {
                    break;
                }
            }
            suffix.push(b'\n');
            end = newline;
        }
        suffix.extend(chunk[..end].iter().rev());
    }
    if position == 0 && lines.len() <= max_records && nonblank(&suffix) {
        suffix.reverse();
        lines.push(suffix);
    }
    let truncated = lines.len() > max_records;
    lines.truncate(max_records);
    lines.reverse();
    Ok((lines, truncated))
}

#[allow(
    dead_code,
    reason = "consumed by the local transcript service in the next port commit"
)]
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ActivityCounts {
    pub(crate) message_count: usize,
    pub(crate) turn_count: usize,
    pub(crate) tool_call_count: usize,
}

#[allow(
    dead_code,
    reason = "consumed by the local transcript service in the next port commit"
)]
pub(crate) fn activity_counts(
    index: &super::index::TranscriptIndex,
    stored_turn_count: Option<usize>,
) -> ActivityCounts {
    let agy_turn_count = if index.source == "agy" {
        stored_turn_count
    } else {
        None
    };
    let turn_count = agy_turn_count.unwrap_or_else(|| {
        index
            .boundaries
            .iter()
            .filter(|boundary| boundary.role == "assistant")
            .count()
    });
    ActivityCounts {
        message_count: index.parsed_message_count,
        turn_count,
        tool_call_count: index.tool_first_open.len(),
    }
}
