use std::collections::BTreeMap;
use std::fs::Metadata;
use std::io;
use std::path::Path;
use std::time::UNIX_EPOCH;

use chrono::{DateTime, Utc};
use gobby_core::admission::py_strip;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::index_sidecar;
use super::message_stats::MessageStats;
use super::normalize::normalize_transcript_records;
use super::parser::{CliFormat, TranscriptParser};
use super::protocol::{ParsedMessage, TokenUsage, TranscriptRecord};
use super::raw_read::TranscriptFile;
use super::reader::LineSource;
use super::render::{rendered_id, starts_group};
use super::render_blocks::{classify_role, role_after_text, skip_render};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptIndex {
    pub raw_record_count: usize,
    pub parsed_message_count: usize,
    pub total_groups: usize,
    pub next_raw_line_no: usize,
    pub next_parser_index: usize,
    pub(super) source: String,
    pub(super) session_id: String,
    pub(super) seek_mode: String,
    pub(super) mtime_ns: i64,
    pub(super) size: u64,
    pub(super) logical_size: Option<u64>,
    pub(super) boundaries: Vec<GroupBoundary>,
    pub(super) parsed_boundaries: Vec<ParsedBoundary>,
    pub(super) tool_first_open: BTreeMap<String, usize>,
    pub(super) role_message_counts: BTreeMap<String, usize>,
    pub(super) session_stats: MessageStats,
    pub(super) safe_to_start_event: bool,
    /// Whether a hidden prompt ended the last group, so the next message starts another.
    pub(super) last_group_closed: bool,
    pub(super) parser_state: Value,
    pub(super) post_pass_adjustments: Vec<RenderedAdjustment>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct GroupBoundary {
    pub(super) group_index: usize,
    pub(super) raw_line_start: usize,
    pub(super) byte_start: u64,
    pub(super) parsed_index_start: usize,
    pub(super) resume_safe: bool,
    pub(super) role: String,
    pub(super) timestamp: String,
    pub(super) rendered_id: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ParsedBoundary {
    pub(super) raw_line_start: usize,
    pub(super) byte_start: u64,
    pub(super) parsed_index_start: usize,
    pub(super) message_index_start: usize,
    pub(super) role_counts_start: BTreeMap<String, usize>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RenderedAdjustment {
    pub(super) group_index: usize,
    pub(super) field: String,
    pub(super) value: Value,
}

pub fn build_index(
    path: &Path,
    format: CliFormat,
    session_id: &str,
) -> io::Result<TranscriptIndex> {
    build_index_with_clock(path, format, session_id, Utc::now)
}

pub(crate) fn build_index_with_clock<'a>(
    file: impl Into<TranscriptFile<'a>>,
    format: CliFormat,
    session_id: &str,
    clock: impl Fn() -> DateTime<Utc> + Send + 'static,
) -> io::Result<TranscriptIndex> {
    let file = file.into();
    let (lines, metadata) = LineSource::open(file)?;
    let index = scan_index(file, &lines, &metadata, format, session_id, None, clock)?;
    check_snapshot(file, &metadata)?;
    Ok(index)
}

pub fn get_or_build_index(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
) -> io::Result<TranscriptIndex> {
    get_or_build_index_with_clock(path, cache_dir, format, session_id, Utc::now)
}

/// Load or build an index, using the supplied clock for missing record timestamps.
pub fn get_or_build_index_with_clock(
    path: &Path,
    cache_dir: &Path,
    format: CliFormat,
    session_id: &str,
    clock: impl Fn() -> DateTime<Utc> + Send + 'static,
) -> io::Result<TranscriptIndex> {
    index_sidecar::get_or_build(path, cache_dir, format, session_id, clock)
}

pub(super) fn mtime_ns(metadata: &Metadata) -> io::Result<i64> {
    let modified = metadata.modified()?;
    let nanos = match modified.duration_since(UNIX_EPOCH) {
        Ok(delta) => delta.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    i64::try_from(nanos).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(super) fn check_snapshot<'a>(
    file: impl Into<TranscriptFile<'a>>,
    before: &Metadata,
) -> io::Result<()> {
    check_same_snapshot(before, &file.into().open()?.metadata()?)
}

pub(super) fn check_same_snapshot(before: &Metadata, after: &Metadata) -> io::Result<()> {
    if before.len() != after.len()
        || before.modified()? != after.modified()?
        || file_identity(before) != file_identity(after)
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "transcript changed while indexing",
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn file_identity(metadata: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
pub(crate) fn file_identity(_metadata: &Metadata) -> (u64, u64) {
    (0, 0)
}

impl TranscriptIndex {
    fn empty(format: CliFormat, session_id: &str, lines: &LineSource) -> Self {
        let (seek_mode, logical_size) = match lines {
            LineSource::Live { .. } => ("byte", None),
            LineSource::Archive(index) => (
                "gzip-block",
                index.as_ref().map(|index| index.uncompressed_size),
            ),
        };
        Self {
            raw_record_count: 0,
            parsed_message_count: 0,
            total_groups: 0,
            next_raw_line_no: 0,
            next_parser_index: 0,
            source: format.name().into(),
            session_id: session_id.into(),
            seek_mode: seek_mode.into(),
            mtime_ns: 0,
            size: 0,
            logical_size,
            boundaries: Vec::new(),
            parsed_boundaries: Vec::new(),
            tool_first_open: BTreeMap::new(),
            role_message_counts: BTreeMap::new(),
            session_stats: MessageStats::default(),
            safe_to_start_event: true,
            last_group_closed: false,
            parser_state: json!({}),
            post_pass_adjustments: Vec::new(),
        }
    }

    pub(super) fn seek_size(&self) -> u64 {
        self.logical_size.unwrap_or(self.size)
    }
}

pub(super) fn scan_index<'a>(
    file: impl Into<TranscriptFile<'a>>,
    lines: &LineSource,
    metadata: &Metadata,
    format: CliFormat,
    session_id: &str,
    prior: Option<TranscriptIndex>,
    clock: impl Fn() -> DateTime<Utc> + Send + 'static,
) -> io::Result<TranscriptIndex> {
    let file = file.into();
    let mut parser = TranscriptParser::new(format, Some(session_id), Some(file.path), clock)
        .in_folder(file.folder);
    parser.start_positioned();
    let (mut index, start_byte) = if let Some(prior) = prior {
        parser.hydrate_state(&prior.parser_state);
        let start = prior.size;
        (prior, start)
    } else {
        (TranscriptIndex::empty(format, session_id, lines), 0)
    };
    let mut current = index
        .boundaries
        .last()
        .filter(|_| !index.last_group_closed)
        .map(|boundary| (boundary.role.clone(), boundary.rendered_id.clone()));
    let mut parser_index = index.next_parser_index;
    let logical_end = lines.visit(file, start_byte, index.next_raw_line_no, |line| {
        index.next_raw_line_no = line.raw_line_no + 1;
        if !py_strip(&line.text).is_empty() {
            index.raw_record_count += 1;
        }
        if format == CliFormat::Grok {
            parser_index = line.raw_line_no;
        }
        let Some(event) = parser.parse_positioned_line(
            &line.text,
            line.raw_line_no,
            Some(line.byte_offset),
            &mut parser_index,
        ) else {
            return true;
        };
        let records = normalize_transcript_records(format, event.records);
        if index.safe_to_start_event
            && index.parsed_boundaries.last().is_none_or(|boundary| {
                index.parsed_message_count - boundary.message_index_start >= 128
            })
        {
            index.parsed_boundaries.push(ParsedBoundary {
                raw_line_start: line.raw_line_no,
                byte_start: line.byte_offset,
                parsed_index_start: event.parsed_index,
                message_index_start: index.parsed_message_count,
                role_counts_start: index.role_message_counts.clone(),
            });
        }
        let mut next_index = index.next_parser_index;
        if records.is_empty() {
            next_index = next_index.max(event.parsed_index.saturating_add(1));
        }
        for (offset, record) in records.iter().enumerate() {
            let message = match record {
                TranscriptRecord::Message(message) => message,
                TranscriptRecord::GroupEnd => {
                    current = None;
                    index.last_group_closed = true;
                    continue;
                }
                TranscriptRecord::ToolEvent(event_tool) => {
                    next_index = next_index.max(event.parsed_index.saturating_add(offset + 1));
                    if format == CliFormat::Agy
                        && event_tool.phase == "begin"
                        && let Some(id) = event_tool.call_id.as_ref().filter(|id| !id.is_empty())
                        && let std::collections::btree_map::Entry::Vacant(entry) =
                            index.tool_first_open.entry(id.clone())
                    {
                        entry.insert(event.parsed_index.saturating_add(offset));
                        index.session_stats.tool_call_count += 1;
                    }
                    continue;
                }
            };
            next_index = next_index.max(message.index.saturating_add(1));
            index.session_stats.record_message(message);
            if skip_render(&message.content_type) {
                continue;
            }
            index.parsed_message_count += 1;
            *index
                .role_message_counts
                .entry(message.role.clone())
                .or_default() += 1;
            let tool_id = message.tool_use_id.as_ref().filter(|id| !id.is_empty());
            if matches!(
                message.content_type.as_str(),
                "tool_result" | "mcp_tool_result"
            ) && tool_id.is_some_and(|id| index.tool_first_open.contains_key(id))
            {
                continue;
            }
            if matches!(message.content_type.as_str(), "tool_use" | "mcp_tool_use")
                && let Some(id) = tool_id
            {
                index
                    .tool_first_open
                    .entry(id.clone())
                    .or_insert(message.index);
            }
            index.last_group_closed = false;
            let role = classify_role(message);
            if current
                .as_ref()
                .is_none_or(|(previous, _)| starts_group(previous, role))
            {
                let rendered_id = rendered_id(session_id, message, role);
                let actual_role = role_after_text(message, role);
                if current
                    .as_ref()
                    .is_none_or(|(_, previous)| *previous != rendered_id)
                {
                    index.boundaries.push(make_boundary(
                        &index,
                        message,
                        actual_role,
                        rendered_id.clone(),
                        line.raw_line_no,
                        line.byte_offset,
                        event.parser_safe && offset == 0,
                    ));
                }
                current = Some((actual_role.into(), rendered_id));
            } else if let Some((role, _)) = &mut current
                && role_after_text(message, role) != role.as_str()
            {
                "system".clone_into(role);
            }
        }
        index.next_parser_index = next_index;
        index.safe_to_start_event = event.parser_safe;
        if format != CliFormat::Grok {
            parser_index = next_index;
        }
        true
    })?;
    if matches!(lines, LineSource::Archive(None)) {
        index.logical_size = Some(logical_end);
    }
    index.total_groups = index.boundaries.len();
    index.mtime_ns = mtime_ns(metadata)?;
    index.size = metadata.len();
    for adjustment in parser.finalize() {
        let end = index
            .boundaries
            .partition_point(|boundary| boundary.parsed_index_start <= adjustment.parsed_index);
        if end == 0 {
            continue;
        }
        let group_index = end - 1;
        let mut value = adjustment.value;
        if adjustment.field == "usage" && value.is_object() {
            value["__type__"] = "TokenUsage".into();
        }
        if let Some(previous) = index.post_pass_adjustments.iter_mut().find(|previous| {
            previous.group_index == group_index && previous.field == adjustment.field
        }) {
            if adjustment.field == "usage"
                && let (Ok(old), Ok(new)) = (
                    serde_json::from_value::<TokenUsage>(previous.value.clone()),
                    serde_json::from_value::<TokenUsage>(value.clone()),
                )
            {
                value = json!({
                    "__type__": "TokenUsage",
                    "input_tokens": old.input_tokens.saturating_add(new.input_tokens),
                    "output_tokens": old.output_tokens.saturating_add(new.output_tokens),
                    "cache_creation_tokens": old.cache_creation_tokens.saturating_add(new.cache_creation_tokens),
                    "cache_read_tokens": old.cache_read_tokens.saturating_add(new.cache_read_tokens),
                });
            }
            previous.value = value;
        } else {
            index.post_pass_adjustments.push(RenderedAdjustment {
                group_index,
                field: adjustment.field,
                value,
            });
        }
    }
    index.parser_state = parser.snapshot_state();
    Ok(index)
}

fn make_boundary(
    index: &TranscriptIndex,
    message: &ParsedMessage,
    role: &str,
    rendered_id: String,
    line: usize,
    byte: u64,
    resume_safe: bool,
) -> GroupBoundary {
    GroupBoundary {
        group_index: index.boundaries.len(),
        raw_line_start: line,
        byte_start: byte,
        parsed_index_start: message.index,
        resume_safe,
        role: role.to_owned(),
        timestamp: message.timestamp.clone(),
        rendered_id,
    }
}

#[cfg(test)]
mod tests;
