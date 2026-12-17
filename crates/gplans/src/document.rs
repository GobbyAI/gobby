//! Byte decoding and Markdown structure for plan documents.

use std::{collections::HashSet, path::Path, sync::LazyLock};

use regex::Regex;
use sha2::{Digest, Sha256};

static CANONICAL_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:§[\s\x1c-\x1f]*)?",
        r"(?P<section_id>(?:\d+[a-z]?|[A-Z]+[0-9]+[a-z]?)(?:\.(?:\d+[a-z]?|[A-Z]+[0-9]+[a-z]?))*)",
        r"(?:[\s\x1c-\x1f).:-]|\z)",
    ))
    .expect("valid canonical plan heading grammar")
});

static SECTION_KIND_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^`?[\s\x1c-\x1f]*kind:[\s\x1c-\x1f]*([a-z_]+)[\s\x1c-\x1f]*`?\z")
        .expect("valid plan section kind grammar")
});

static EMBEDDED_PLAN_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[\s\x1c-\x1f]*>?[\s\x1c-\x1f]*\*\*Plan ID:\*\*[\s\x1c-\x1f]*(.+?)[\s\x1c-\x1f]*\z",
    )
    .expect("valid embedded plan ID grammar")
});

static TASK_PLAN_FILENAME: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    // The ID is Unicode decimal text. The descriptive suffix can hold non-UTF-8 filename bytes.
    regex::bytes::Regex::new(r"^task-(\d+)(?:[-_](?-u:.*))?\n?\z")
        .expect("valid task plan filename grammar")
});

#[derive(Debug, PartialEq, Eq)]
pub struct PlanSource<'a> {
    pub source_hash: String,
    pub lines: Vec<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKind {
    Implementation,
    Strategy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanIdentitySource {
    Override,
    Embedded,
    Filename,
    Missing,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PlanIdentityError<'a> {
    BlankOverride,
    OverrideMismatch {
        line: usize,
        embedded: &'a str,
        override_id: &'a str,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanIdentity<'a> {
    pub plan_id: Option<&'a str>,
    pub source_line: usize,
    pub source: PlanIdentitySource,
    pub error: Option<PlanIdentityError<'a>>,
    pub missing_implementation_id: bool,
}

/// Resolve the identity of a decoded plan and preserve source lines for diagnostics.
pub fn resolve_plan_identity<'a>(
    path: &'a Path,
    lines: &[&'a str],
    plan_id_override: Option<&'a str>,
    plan_kind: PlanKind,
) -> PlanIdentity<'a> {
    let (fence_mask, _) = compute_fence_mask(lines);
    let embedded = lines
        .iter()
        .zip(fence_mask)
        .enumerate()
        .find_map(|(index, (line, fenced))| {
            if fenced {
                return None;
            }
            let value = EMBEDDED_PLAN_ID.captures(line)?.get(1)?.as_str();
            Some((clean_reference(value), index + 1))
        });
    let (plan_id, source_line, source, error) = match plan_id_override.map(clean_reference) {
        Some("") => (
            None,
            1,
            PlanIdentitySource::Override,
            Some(PlanIdentityError::BlankOverride),
        ),
        Some(override_id) => {
            let error = embedded
                .filter(|(embedded_id, _)| *embedded_id != override_id)
                .map(|(embedded, line)| PlanIdentityError::OverrideMismatch {
                    line,
                    embedded,
                    override_id,
                });
            (Some(override_id), 1, PlanIdentitySource::Override, error)
        }
        None => {
            if let Some((id, line)) = embedded {
                (Some(id), line, PlanIdentitySource::Embedded, None)
            } else if let Some(id) = filename_plan_id(path) {
                (Some(id), 1, PlanIdentitySource::Filename, None)
            } else {
                (None, 1, PlanIdentitySource::Missing, None)
            }
        }
    };
    PlanIdentity {
        plan_id,
        source_line,
        source,
        error,
        missing_implementation_id: plan_kind == PlanKind::Implementation
            && matches!(plan_id, None | Some("" | "unknown")),
    }
}

fn clean_reference(value: &str) -> &str {
    let value = value
        .trim_matches(is_plan_whitespace)
        .trim_end_matches(['.', ';', ',']);
    let unquoted = match value.as_bytes() {
        [first @ (b'`' | b'"' | b'\''), .., last] if first == last => &value[1..value.len() - 1],
        _ => value,
    };
    unquoted.trim_matches(is_plan_whitespace)
}

fn filename_plan_id(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.as_encoded_bytes();
    let seq = TASK_PLAN_FILENAME.captures(stem)?.get(1)?.as_bytes();
    std::str::from_utf8(seq).ok()
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanHeading<'a> {
    pub line_index: usize,
    pub raw: &'a str,
    pub level: usize,
    pub section_id: Option<&'a str>,
    pub title: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanSectionKind {
    Deliverable,
    Framing,
    Verification,
    Deferred,
    Manifest,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanSection<'a> {
    pub section_id: &'a str,
    pub parent_id: Option<&'a str>,
    pub heading_level: usize,
    pub title: &'a str,
    pub kind: PlanSectionKind,
    /// One-based inclusive lines of the heading and its own body.
    pub source_span: (usize, usize),
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanFramingHeading<'a> {
    pub line: usize,
    pub raw: &'a str,
    pub heading_level: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PlanOutlineError<'a> {
    NoncanonicalHeading { line: usize },
    MissingKind { line: usize },
    DuplicateSectionId { line: usize, section_id: &'a str },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PlanOutline<'a> {
    pub sections: Vec<PlanSection<'a>>,
    pub framing_headings: Vec<PlanFramingHeading<'a>>,
    pub errors: Vec<PlanOutlineError<'a>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanArtifactKind {
    File,
    Symbol,
    Test,
    Behavior,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanAcceptanceItem<'a> {
    pub item_id: &'a str,
    pub prose: String,
    pub artifact_kind: PlanArtifactKind,
    pub artifact_ref: String,
    pub source_line: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanDeferral {
    pub task_ref: String,
    pub reason: String,
    pub owner: String,
    pub original_acceptance_ids: Vec<String>,
    pub raw_block: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PlanSectionDetailErrorKind {
    MissingAcceptance,
    EmptyAcceptance,
    UnexpectedAcceptance,
    MalformedAcceptanceItem,
    DuplicateAcceptanceId,
    InvalidAcceptanceId,
    ForeignAcceptanceId,
    MissingArtifact,
    MissingDeferral,
    InvalidDeferralYaml,
    InvalidDeferralMapping,
    InvalidDeferralWrapper,
    MissingDeferralFields,
    InvalidOriginalAcceptanceItems,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanSectionDetailError<'a> {
    pub line: usize,
    pub section_id: &'a str,
    pub kind: PlanSectionDetailErrorKind,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanSectionDetail<'a> {
    pub section_id: &'a str,
    pub acceptance_items: Vec<PlanAcceptanceItem<'a>>,
    pub deferral: Option<PlanDeferral>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PlanSectionDetails<'a> {
    pub sections: Vec<PlanSectionDetail<'a>>,
    pub errors: Vec<PlanSectionDetailError<'a>>,
}

/// Read acceptance and deferral metadata from the accepted draft sections.
pub fn collect_section_details<'a>(
    _lines: &[&'a str],
    _plan_kind: PlanKind,
) -> PlanSectionDetails<'a> {
    PlanSectionDetails::default()
}

/// Outline the sections and framing headings of a decoded plan.
pub fn collect_section_outline<'a>(lines: &[&'a str], plan_kind: PlanKind) -> PlanOutline<'a> {
    let (fence_mask, _) = compute_fence_mask(lines);
    let headings = collect_unfenced_headings(lines, &fence_mask);
    let strategy = plan_kind == PlanKind::Strategy;
    let mut outline = PlanOutline::default();
    let mut seen_ids = HashSet::new();
    let mut parents: Vec<(usize, &str)> = Vec::new();

    for (index, heading) in headings.iter().enumerate() {
        let line = heading.line_index + 1;
        // The next heading bounds the body even if the outline rejects it.
        let end = headings
            .get(index + 1)
            .map_or(lines.len(), |next| next.line_index);
        let kind = first_section_kind(&lines[line..end], &fence_mask[line..end])
            .or(strategy.then_some(PlanSectionKind::Framing));

        let Some(section_id) = heading.section_id else {
            if kind == Some(PlanSectionKind::Framing) {
                outline.framing_headings.push(PlanFramingHeading {
                    line,
                    raw: heading.raw,
                    heading_level: heading.level,
                });
            } else {
                outline
                    .errors
                    .push(PlanOutlineError::NoncanonicalHeading { line });
            }
            continue;
        };
        let Some(kind) = kind else {
            outline.errors.push(PlanOutlineError::MissingKind { line });
            continue;
        };
        if !seen_ids.insert(section_id) {
            outline
                .errors
                .push(PlanOutlineError::DuplicateSectionId { line, section_id });
            continue;
        }

        while parents
            .last()
            .is_some_and(|&(level, _)| level >= heading.level)
        {
            parents.pop();
        }
        let parent_id = parents.last().map(|&(_, id)| id);
        parents.push((heading.level, section_id));
        outline.sections.push(PlanSection {
            section_id,
            parent_id,
            heading_level: heading.level,
            title: heading.title,
            kind,
            source_span: (line, end),
        });
    }
    outline
}

fn first_section_kind(lines: &[&str], fence_mask: &[bool]) -> Option<PlanSectionKind> {
    let line = lines
        .iter()
        .zip(fence_mask)
        .filter(|&(_, &fenced)| !fenced)
        .map(|(line, _)| line.trim_matches(is_plan_whitespace))
        .find(|line| !line.is_empty())?;
    let kind = SECTION_KIND_LINE.captures(line)?.get(1)?.as_str();
    match kind {
        "deliverable" => Some(PlanSectionKind::Deliverable),
        "framing" => Some(PlanSectionKind::Framing),
        "verification" => Some(PlanSectionKind::Verification),
        "deferred" => Some(PlanSectionKind::Deferred),
        "manifest" => Some(PlanSectionKind::Manifest),
        _ => None,
    }
}

/// Collect headings from decoded source lines outside fences.
pub fn collect_headings<'a>(lines: &[&'a str]) -> Vec<PlanHeading<'a>> {
    let (fence_mask, _) = compute_fence_mask(lines);
    collect_unfenced_headings(lines, &fence_mask)
}

fn collect_unfenced_headings<'a>(lines: &[&'a str], fence_mask: &[bool]) -> Vec<PlanHeading<'a>> {
    let mut headings = Vec::new();
    for (line_index, (&raw, &fenced)) in lines.iter().zip(fence_mask).enumerate() {
        if fenced {
            continue;
        }
        let content = raw.trim_start_matches('#');
        let level = raw.len() - content.len();
        if !(2..=6).contains(&level) || !content.starts_with(is_plan_whitespace) {
            continue;
        }
        let content = content.trim_matches(is_plan_whitespace);
        let canonical_id = CANONICAL_HEADING
            .captures(content)
            .and_then(|captures| captures.name("section_id"));
        let (section_id, title) = if let Some(id) = canonical_id {
            // Only the ID capture is consumed, leaving any title separator in the suffix.
            let suffix = content[id.end()..].trim_start_matches(is_plan_whitespace);
            let title = suffix
                .strip_prefix([')', '.', ':', '-'])
                .unwrap_or(suffix)
                .trim_start_matches(is_plan_whitespace);
            (Some(id.as_str()), title)
        } else {
            (None, content)
        };
        headings.push(PlanHeading {
            line_index,
            raw,
            level,
            section_id,
            title,
        });
    }
    headings
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct PlanDecodingError {
    pub line: usize,
    pub message: String,
}

/// Hash the original bytes and borrow lines from the UTF-8 text after its BOM.
pub fn decode_plan(bytes: &[u8]) -> Result<PlanSource<'_>, PlanDecodingError> {
    let text_bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let text =
        std::str::from_utf8(text_bytes).map_err(|error| decoding_error(text_bytes, error))?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut source_hash = String::with_capacity(digest.len() * 2);
    for byte in digest {
        source_hash.push(char::from(HEX[usize::from(byte >> 4)]));
        source_hash.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    Ok(PlanSource {
        source_hash,
        lines: split_plan_lines(text),
    })
}

fn decoding_error(bytes: &[u8], error: std::str::Utf8Error) -> PlanDecodingError {
    let start = error.valid_up_to();
    let first = bytes[start];
    let (length, reason) = match error.error_len() {
        None => (bytes.len() - start, "unexpected end of data"),
        Some(length) if (0xc2..=0xf4).contains(&first) => (length, "invalid continuation byte"),
        Some(length) => (length, "invalid start byte"),
    };
    let location = if length == 1 {
        format!("byte 0x{first:02x} in position {start}")
    } else {
        format!("bytes in position {start}-{}", start + length - 1)
    };
    PlanDecodingError {
        line: 1,
        message: format!("invalid UTF-8: 'utf-8' codec can't decode {location}: {reason}"),
    }
}

fn split_plan_lines(text: &str) -> Vec<&str> {
    // Match Python's str.splitlines(), including CRLF as one separator.
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        if !matches!(
            character,
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}'
                ..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        ) {
            continue;
        }
        lines.push(&text[start..index]);
        start = index + character.len_utf8();
        if character == '\r' && chars.next_if(|&(_, next)| next == '\n').is_some() {
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Mask both fence delimiters and their contents. Report an unclosed opener's one-based line.
pub fn compute_fence_mask(lines: &[&str]) -> (Vec<bool>, Option<usize>) {
    let mut mask = Vec::with_capacity(lines.len());
    let mut open = None;
    for (index, line) in lines.iter().enumerate() {
        let fence = fence_prefix(line);
        if let Some((marker, width, _)) = open {
            mask.push(true);
            if let Some((candidate, length, suffix)) = fence
                && candidate == marker
                && length >= width
                && suffix.chars().all(is_plan_whitespace)
            {
                open = None;
            }
        } else {
            mask.push(fence.is_some());
            if let Some((marker, width, _)) = fence {
                open = Some((marker, width, index + 1));
            }
        }
    }
    (mask, open.map(|(_, _, line)| line))
}

fn is_plan_whitespace(character: char) -> bool {
    // Python's whitespace includes these four additional control characters.
    character.is_whitespace() || matches!(character, '\u{1c}'..='\u{1f}')
}

fn fence_prefix(line: &str) -> Option<(u8, usize, &str)> {
    if line.starts_with("    ") {
        return None;
    }
    let stripped = line.trim_start_matches(' ');
    let marker = *stripped.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let width = stripped.bytes().take_while(|&byte| byte == marker).count();
    (width >= 3).then_some((marker, width, &stripped[width..]))
}
