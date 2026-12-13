//! Bounded latest-turn selection from an admitted live transcript handle.

use std::io::SeekFrom;

use gobby_sessions::transcripts::parser::{RawLine, TranscriptParser};
use gobby_sessions::transcripts::protocol::TranscriptRecord;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{EvidenceReadUnavailable, TranscriptHandle, hex};
use crate::normalize::pyre::py_strip;

const CHUNK_BYTES: u64 = 64 * 1024;
const MAX_TURN_BYTES: u64 = 1024 * 1024;
const TAIL_BYTES: u64 = 1024;

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct TurnBoundary {
    pub path: String,
    pub offset: u64,
    pub tail_sha256: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TurnLine {
    pub byte_offset: u64,
    pub raw_line_no: usize,
    pub text: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TurnRead {
    pub lines: Vec<TurnLine>,
    pub boundary: Option<TurnBoundary>,
}

/// Return complete lines from the most recent prompt or the saved offset.
pub fn read_latest_turn(
    handle: &mut dyn TranscriptHandle,
    path: &str,
    saved_boundary: Option<&Value>,
    mut new_parser: impl FnMut() -> TranscriptParser,
) -> Result<TurnRead, EvidenceReadUnavailable> {
    let size = handle
        .seek(SeekFrom::End(0))
        .map_err(|_| EvidenceReadUnavailable)?;
    let floor = resume_offset(handle, path, size, saved_boundary)?.unwrap_or(0);
    let lower = floor.max(size.saturating_sub(MAX_TURN_BYTES));
    let mut position = size;
    let mut end = None;
    let mut head = Vec::new();
    let mut chunks = Vec::new();
    let mut prompt = None;
    while position > lower && prompt.is_none() {
        let start = lower.max(position.saturating_sub(CHUNK_BYTES));
        let mut data = read_range(handle, start, position)?;
        position = start;
        data.append(&mut head);
        if end.is_none() {
            let Some(last_newline) = data.iter().rposition(|&byte| byte == b'\n') else {
                head = data;
                continue;
            };
            let complete = last_newline + 1;
            end = Some(start + complete as u64);
            data.truncate(complete);
        }
        let skip = if start == floor {
            0
        } else if let Some(first_newline) = data.iter().position(|&byte| byte == b'\n') {
            first_newline + 1
        } else {
            head = data;
            continue;
        };
        let lines = split_lines(&data[skip..], start + skip as u64)?;
        data.truncate(skip);
        head = data;
        prompt = latest_prompt(&mut new_parser(), &lines);
        chunks.push(lines);
    }
    let Some(end) = end else {
        return Ok(TurnRead::default());
    };
    let tail_sha256 = tail_digest(handle, end)?;
    let lines = chunks
        .into_iter()
        .rev()
        .flatten()
        .filter(|line| prompt.is_none_or(|start| line.byte_offset >= start))
        .collect();
    Ok(TurnRead {
        lines,
        boundary: Some(TurnBoundary {
            path: path.to_owned(),
            offset: end,
            tail_sha256,
        }),
    })
}

fn resume_offset(
    handle: &mut dyn TranscriptHandle,
    path: &str,
    size: u64,
    saved: Option<&Value>,
) -> Result<Option<u64>, EvidenceReadUnavailable> {
    let Some(saved) = saved.filter(|saved| saved.get("path").and_then(Value::as_str) == Some(path))
    else {
        return Ok(None);
    };
    let Some(offset) = saved
        .get("offset")
        .and_then(Value::as_u64)
        .filter(|offset| (1..=size).contains(offset))
    else {
        return Ok(None);
    };
    let actual = tail_digest(handle, offset)?;
    Ok(
        (saved.get("tail_sha256").and_then(Value::as_str) == Some(actual.as_str()))
            .then_some(offset),
    )
}

fn tail_digest(
    handle: &mut dyn TranscriptHandle,
    end: u64,
) -> Result<String, EvidenceReadUnavailable> {
    let tail = read_range(handle, end.saturating_sub(TAIL_BYTES), end)?;
    Ok(hex(&Sha256::digest(tail)))
}

fn read_range(
    handle: &mut dyn TranscriptHandle,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, EvidenceReadUnavailable> {
    let length = usize::try_from(end - start).map_err(|_| EvidenceReadUnavailable)?;
    let mut bytes = vec![0; length];
    handle
        .seek(SeekFrom::Start(start))
        .map_err(|_| EvidenceReadUnavailable)?;
    handle
        .read_exact(&mut bytes)
        .map_err(|_| EvidenceReadUnavailable)?;
    Ok(bytes)
}

// Python's bytes.splitlines retains CRLF as one terminator and also splits bare CR.
fn split_lines(data: &[u8], offset: u64) -> Result<Vec<TurnLine>, EvidenceReadUnavailable> {
    let text = std::str::from_utf8(data).map_err(|_| EvidenceReadUnavailable)?;
    let mut start = 0;
    let mut lines = Vec::new();
    let ends = data
        .iter()
        .enumerate()
        .filter_map(|(index, &byte)| {
            let following = data.get(index + 1);
            (byte == b'\n' || (byte == b'\r' && following != Some(&b'\n'))).then_some(index + 1)
        })
        .chain(std::iter::once(data.len()));
    for end in ends {
        if end == start {
            continue;
        }
        lines.push(TurnLine {
            byte_offset: offset + start as u64,
            raw_line_no: lines.len(),
            text: text[start..end].to_owned(),
        });
        start = end;
    }
    Ok(lines)
}

fn latest_prompt(parser: &mut TranscriptParser, lines: &[TurnLine]) -> Option<u64> {
    let start = lines.first()?.byte_offset;
    let raw = lines.iter().map(|line| RawLine {
        text: &line.text,
        raw_line_no: line.raw_line_no,
    });
    parser
        .parse_positioned_events(raw, 0)
        .into_iter()
        .rev()
        .find_map(|event| {
            let offset = event.byte_offset?;
            event
                .records
                .iter()
                .any(|record| {
                    matches!(record, TranscriptRecord::Message(message)
                if message.role == "user" && message.content_type == "text"
                && message.content.as_str().is_none_or(|text| !py_strip(text).is_empty()))
                })
                .then_some(start + offset)
        })
}

#[cfg(test)]
mod tests;
