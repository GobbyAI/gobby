use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::index::{
    TranscriptIndex, build_index_with_clock, check_snapshot, get_or_build_index_with_clock,
    mtime_ns,
};
use super::normalize::normalize_transcript_records;
use super::parser::{CliFormat, TranscriptParser};
use super::raw_read::TranscriptFile;
use super::reader::LineSource;
use super::render::{RenderState, RenderedMessage};

const MAX_SPAN_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowOrder {
    Head,
    Tail,
}

#[derive(Clone, Copy, Debug)]
pub struct WindowRequest {
    pub order: WindowOrder,
    pub offset: usize,
    pub limit: usize,
    pub max_span: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowResult {
    pub groups: Vec<RenderedMessage>,
    pub returned_count: usize,
    pub total_groups: usize,
    pub parsed_message_count: usize,
    pub degraded: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub degraded_reason: Option<String>,
}

pub fn render_window(
    path: &Path,
    format: CliFormat,
    session_id: &str,
    request: WindowRequest,
    cache: Option<&Path>,
) -> io::Result<WindowResult> {
    render_window_with_clock(path, format, session_id, request, cache, Utc::now)
}

/// Render a page with the same fallback clock for indexing and replay, keeping the index in
/// `cache` when one is given and building it in memory otherwise. The caller names the
/// cache directory, so nothing here writes under the Gobby home unasked.
pub fn render_window_with_clock(
    path: &Path,
    format: CliFormat,
    session_id: &str,
    request: WindowRequest,
    cache: Option<&Path>,
    clock: impl Fn() -> DateTime<Utc> + Clone + Send + 'static,
) -> io::Result<WindowResult> {
    let index = match cache {
        Some(cache) => {
            get_or_build_index_with_clock(path, cache, format, session_id, clock.clone())?
        }
        None => build_index_with_clock(path, format, session_id, clock.clone())?,
    };
    render_indexed_window(path, format, session_id, &index, request, clock)
}

/// Render a page from an index already built for `file`, so a scan over one snapshot
/// indexes it once. A file that changed since the index was built is refused.
pub(crate) fn render_indexed_window<'a>(
    file: impl Into<TranscriptFile<'a>>,
    format: CliFormat,
    session_id: &str,
    index: &TranscriptIndex,
    request: WindowRequest,
    clock: impl Fn() -> DateTime<Utc> + Clone + Send + 'static,
) -> io::Result<WindowResult> {
    render_covered_window(file, format, session_id, index, request, false, clock)
}

/// Renders the last group from a byte index whose transcript may have grown since, reading
/// only the bytes the index covers.
pub(super) fn render_resumable_tail(
    file: TranscriptFile<'_>,
    format: CliFormat,
    session_id: &str,
    index: &TranscriptIndex,
    clock: impl Fn() -> DateTime<Utc> + Clone + Send + 'static,
) -> io::Result<WindowResult> {
    let request = WindowRequest {
        limit: 1,
        offset: 0,
        order: WindowOrder::Tail,
        max_span: None,
    };
    render_covered_window(file, format, session_id, index, request, true, clock)
}

fn render_covered_window<'a>(
    file: impl Into<TranscriptFile<'a>>,
    format: CliFormat,
    session_id: &str,
    index: &TranscriptIndex,
    request: WindowRequest,
    allow_growth: bool,
    clock: impl Fn() -> DateTime<Utc> + Clone + Send + 'static,
) -> io::Result<WindowResult> {
    let file = file.into();
    let mut result = WindowResult {
        groups: Vec::new(),
        returned_count: 0,
        total_groups: index.total_groups,
        parsed_message_count: index.parsed_message_count,
        degraded: false,
        degraded_reason: None,
    };
    let (start, end) = requested_range(index.total_groups, request);
    if start >= end {
        return Ok(result);
    }
    let max_span = request.max_span.unwrap_or(MAX_SPAN_BYTES);
    let (start, end) = select_range(index, start, end, request.order, max_span);
    let resume = resume_group(index, start);
    let boundary = &index.boundaries[resume];
    let window_start = index.boundaries[start].parsed_index_start;
    let mut parser = TranscriptParser::new(format, Some(session_id), Some(file.path), clock)
        .in_folder(file.folder);
    parser.hydrate_state(&index.parser_state);
    parser.start_positioned();
    let mut parser_index = boundary.parsed_index_start;
    let mut renderer = RenderState::default();
    let mut page = BTreeMap::new();
    let mut extension: Option<Vec<ToolPosition>> = None;
    let mut stopped = false;
    let mut last_completed = None;
    let (lines, metadata) = LineSource::open(file)?;
    let mtime = mtime_ns(&metadata)?;
    let unchanged = metadata.len() == index.size && mtime == index.mtime_ns;
    let grown = allow_growth && metadata.len() >= index.size && mtime >= index.mtime_ns;
    if !unchanged && !grown {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "transcript changed before window replay",
        ));
    }
    lines.visit(file, boundary.byte_start, boundary.raw_line_start, |line| {
        if allow_growth && line.byte_offset >= index.size {
            return false;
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
        for (group, message) in
            renderer.replay(session_id, &records, &index.tool_first_open, window_start)
        {
            let group = resume + group;
            last_completed = Some(last_completed.map_or(group, |old: usize| old.max(group)));
            if (start..end).contains(&group) {
                page.insert(group, message);
            }
        }
        if let Some(pending) = &extension {
            if extension_resolved(&page, pending) {
                stopped = true;
            } else if line.byte_offset.saturating_sub(boundary.byte_start) > max_span {
                result.degraded = true;
                stopped = true;
            }
        } else if end < index.total_groups && last_completed.is_some_and(|group| group >= end - 1) {
            let pending = pending_calls(&page);
            if pending.is_empty() {
                stopped = true;
            }
            extension = Some(pending);
        }
        !stopped
    })?;
    check_snapshot(file, &metadata)?;
    if !stopped && let Some(message) = renderer.finish() {
        let group = last_completed.map_or(resume, |group| group + 1);
        if (start..end).contains(&group) {
            page.insert(group, message);
        }
    }
    for adjustment in &index.post_pass_adjustments {
        if let Some(message) = page.get_mut(&adjustment.group_index)
            && adjustment.field == "usage"
        {
            message.usage = serde_json::from_value(adjustment.value.clone()).ok();
        }
    }
    result.groups = page.into_values().collect();
    result.returned_count = result.groups.len();
    result.degraded_reason = result.degraded.then(|| "max_span_exceeded".into());
    Ok(result)
}

fn requested_range(total: usize, request: WindowRequest) -> (usize, usize) {
    match request.order {
        WindowOrder::Head => (
            request.offset.min(total),
            request.offset.saturating_add(request.limit).min(total),
        ),
        WindowOrder::Tail => {
            let end = total.saturating_sub(request.offset);
            (end.saturating_sub(request.limit), end)
        }
    }
}

fn resume_group(index: &TranscriptIndex, start: usize) -> usize {
    index.boundaries[..=start]
        .iter()
        .rposition(|boundary| boundary.resume_safe)
        .unwrap_or(0)
}

fn select_range(
    index: &TranscriptIndex,
    mut start: usize,
    mut end: usize,
    order: WindowOrder,
    max_span: u64,
) -> (usize, usize) {
    let mut base = index.boundaries[resume_group(index, start)].byte_start;
    while end - start > 1 {
        let stop = index
            .boundaries
            .get(end)
            .map_or_else(|| index.seek_size(), |boundary| boundary.byte_start);
        if stop.saturating_sub(base) <= max_span {
            break;
        }
        if order == WindowOrder::Tail {
            start += 1;
            base = index.boundaries[resume_group(index, start)].byte_start;
        } else {
            end -= 1;
        }
    }
    (start, end)
}

type ToolPosition = (usize, usize, usize);

fn pending_calls(page: &BTreeMap<usize, RenderedMessage>) -> Vec<ToolPosition> {
    let mut pending = Vec::new();
    for (&group, message) in page {
        for (block_index, block) in message.content_blocks.iter().enumerate() {
            for (call_index, call) in block.tool_calls.iter().flatten().enumerate() {
                if call["status"] != "completed" {
                    pending.push((group, block_index, call_index));
                }
            }
        }
    }
    pending
}

fn extension_resolved(page: &BTreeMap<usize, RenderedMessage>, pending: &[ToolPosition]) -> bool {
    pending.iter().all(|&(group, block, call)| {
        page.get(&group)
            .and_then(|message| message.content_blocks.get(block))
            .and_then(|block| block.tool_calls.as_ref()?.get(call))
            .is_some_and(|call| call["status"] == "completed")
    })
}
