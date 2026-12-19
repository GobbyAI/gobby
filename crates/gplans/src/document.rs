//! Byte decoding and Markdown structure for plan documents.

mod manifest;

pub use manifest::{
    PlanManifest, PlanManifestEntry, PlanManifestError, PlanManifestErrorKind, PlanManifestField,
    PlanManifestInvariantError, PlanManifestInvariantErrorKind, collect_draft_manifest,
    validate_manifest_invariants,
};

use std::{collections::HashSet, path::Path, sync::LazyLock};

use regex::Regex;

use std::{fmt, marker::PhantomData};

use serde::{
    Deserialize, Deserializer,
    de::{
        Error, IgnoredAny, MapAccess, SeqAccess, Visitor,
        value::{MapAccessDeserializer, SeqAccessDeserializer},
    },
};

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

const ACCEPTANCE_MARKER: &str = "**Acceptance:**";

static ACCEPTANCE_BULLET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^[\s\x1c-\x1f]*-[\s\x1c-\x1f]+([A-Za-z0-9]+(?:\.[A-Za-z0-9]+)+)",
        r"(?:[\s\x1c-\x1f]+(?:-|—)[\s\x1c-\x1f]+(.*)\z)?",
    ))
    .expect("valid plan acceptance bullet grammar")
});

static ARTIFACT_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:file|symbol|test|behavior):").expect("valid plan artifact marker grammar")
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
    InvalidDeferralField,
    InvalidOriginalAcceptanceItems,
}

use PlanSectionDetailErrorKind as DetailError;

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

/// Read metadata for accepted deliverable and deferred sections, and report detail errors.
pub fn collect_section_details<'a>(
    lines: &[&'a str],
    plan_kind: PlanKind,
) -> PlanSectionDetails<'a> {
    let (fence_mask, _) = compute_fence_mask(lines);
    let outline = collect_section_outline_with_mask(lines, &fence_mask, plan_kind);
    let mut details = PlanSectionDetails::default();
    for section in outline.sections {
        let (heading_line, end) = section.source_span;
        let body = &lines[heading_line..end];
        let mask = &fence_mask[heading_line..end];
        let marker = body.iter().zip(mask).position(|(line, &fenced)| {
            !fenced && line.trim_matches(is_plan_whitespace) == ACCEPTANCE_MARKER
        });
        let section_id = section.section_id;
        match section.kind {
            PlanSectionKind::Deliverable => {
                let acceptance_items = if let Some(marker) = marker {
                    parse_acceptance_items(body, mask, marker, &section, &mut details.errors)
                } else {
                    push_detail_error(
                        &mut details.errors,
                        section_id,
                        heading_line,
                        DetailError::MissingAcceptance,
                    );
                    Vec::new()
                };
                details.sections.push(PlanSectionDetail {
                    section_id,
                    acceptance_items,
                    deferral: None,
                });
            }
            PlanSectionKind::Deferred => {
                let deferral = match find_yaml_block(body) {
                    Some((index, block)) => match parse_deferral(block) {
                        Ok(deferral) => Some(deferral),
                        Err(kind) => {
                            push_detail_error(
                                &mut details.errors,
                                section_id,
                                heading_line + index + 1,
                                kind,
                            );
                            None
                        }
                    },
                    None => {
                        push_detail_error(
                            &mut details.errors,
                            section_id,
                            heading_line,
                            DetailError::MissingDeferral,
                        );
                        None
                    }
                };
                details.sections.push(PlanSectionDetail {
                    section_id,
                    acceptance_items: Vec::new(),
                    deferral,
                });
            }
            _ => {}
        }
        if let Some(marker) = marker
            && section.kind != PlanSectionKind::Deliverable
            && (section.kind != PlanSectionKind::Framing
                || first_section_kind(body, mask).is_some())
        {
            push_detail_error(
                &mut details.errors,
                section_id,
                heading_line + marker + 1,
                DetailError::UnexpectedAcceptance,
            );
        }
    }
    details
}

/// Outline the sections and framing headings of a decoded plan.
pub fn collect_section_outline<'a>(lines: &[&'a str], plan_kind: PlanKind) -> PlanOutline<'a> {
    let (fence_mask, _) = compute_fence_mask(lines);
    collect_section_outline_with_mask(lines, &fence_mask, plan_kind)
}

fn collect_section_outline_with_mask<'a>(
    lines: &[&'a str],
    fence_mask: &[bool],
    plan_kind: PlanKind,
) -> PlanOutline<'a> {
    let headings = collect_unfenced_headings(lines, fence_mask);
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

fn push_detail_error<'a>(
    errors: &mut Vec<PlanSectionDetailError<'a>>,
    section_id: &'a str,
    line: usize,
    kind: DetailError,
) {
    errors.push(PlanSectionDetailError {
        line,
        section_id,
        kind,
    });
}

struct PendingAcceptance<'a> {
    item_id: &'a str,
    prose: String,
    source_line: usize,
}

fn parse_acceptance_items<'a>(
    body: &[&'a str],
    fence_mask: &[bool],
    marker: usize,
    section: &PlanSection<'a>,
    errors: &mut Vec<PlanSectionDetailError<'a>>,
) -> Vec<PlanAcceptanceItem<'a>> {
    let first_body_line = section.source_span.0 + 1;
    let section_id = section.section_id;
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let mut pending: Option<PendingAcceptance<'a>> = None;
    let mut crossed_blank = false;

    for (index, (&line, &fenced)) in body.iter().zip(fence_mask).enumerate().skip(marker + 1) {
        if fenced {
            continue;
        }
        let source_line = first_body_line + index;
        if let Some(captures) = ACCEPTANCE_BULLET.captures(line) {
            finish_acceptance(pending.take(), section_id, &mut seen, &mut items, errors);
            let Some(item_id) = captures.get(1) else {
                continue;
            };
            if let Some(prose) = captures.get(2) {
                pending = Some(PendingAcceptance {
                    item_id: item_id.as_str(),
                    prose: prose.as_str().trim_matches(is_plan_whitespace).to_owned(),
                    source_line,
                });
            } else {
                push_detail_error(
                    errors,
                    section_id,
                    source_line,
                    DetailError::MalformedAcceptanceItem,
                );
            }
            crossed_blank = false;
        } else if let Some(current) = &mut pending {
            let content = line.trim_matches(is_plan_whitespace);
            if content.is_empty() {
                crossed_blank = true;
            } else if crossed_blank && !line.starts_with(is_plan_whitespace) {
                break;
            } else {
                if !current.prose.is_empty() {
                    current.prose.push(' ');
                }
                current.prose.push_str(content);
            }
        }
    }
    finish_acceptance(pending, section_id, &mut seen, &mut items, errors);
    if items.is_empty() {
        push_detail_error(
            errors,
            section_id,
            first_body_line + marker,
            DetailError::EmptyAcceptance,
        );
    }
    items
}

fn finish_acceptance<'a>(
    pending: Option<PendingAcceptance<'a>>,
    section_id: &'a str,
    seen: &mut HashSet<&'a str>,
    items: &mut Vec<PlanAcceptanceItem<'a>>,
    errors: &mut Vec<PlanSectionDetailError<'a>>,
) {
    let Some(PendingAcceptance {
        item_id,
        prose,
        source_line,
    }) = pending
    else {
        return;
    };
    let kind = if !seen.insert(item_id) {
        DetailError::DuplicateAcceptanceId
    } else if !is_dotted_id(item_id) {
        DetailError::InvalidAcceptanceId
    } else if !item_id
        .strip_prefix(section_id)
        .is_some_and(|suffix| suffix.starts_with('.'))
    {
        DetailError::ForeignAcceptanceId
    } else if let Some((artifact_kind, artifact_ref)) = first_artifact(&prose) {
        let artifact_ref = artifact_ref.to_owned();
        items.push(PlanAcceptanceItem {
            item_id,
            prose,
            artifact_kind,
            artifact_ref,
            source_line,
        });
        return;
    } else {
        DetailError::MissingArtifact
    };
    push_detail_error(errors, section_id, source_line, kind);
}

fn is_dotted_id(value: &str) -> bool {
    CANONICAL_HEADING
        .captures(value)
        .and_then(|captures| captures.name("section_id"))
        .is_some_and(|id| id.as_str() == value)
}

fn first_artifact(prose: &str) -> Option<(PlanArtifactKind, &str)> {
    let mut remaining = prose;
    while let Some(marker) = ARTIFACT_MARKER.find(remaining) {
        let kind = match marker.as_str() {
            "file:" => PlanArtifactKind::File,
            "symbol:" => PlanArtifactKind::Symbol,
            "test:" => PlanArtifactKind::Test,
            _ => PlanArtifactKind::Behavior,
        };
        let body = remaining[marker.end()..].trim_start_matches(is_plan_whitespace);
        let quoted_width = body
            .chars()
            .next()
            .filter(|character| matches!(character, '`' | '"' | '\''))
            .and_then(|quote| body[1..].find(quote))
            .filter(|&width| width > 0)
            .map(|width| width + 2);
        let width = quoted_width.unwrap_or_else(|| {
            ARTIFACT_MARKER
                .find_iter(body)
                .find(|next| body[..next.start()].ends_with(is_plan_whitespace))
                .map_or(body.len(), |next| next.start())
        });
        let artifact_ref = clean_reference(&body[..width]);
        if !artifact_ref.is_empty() {
            return Some((kind, artifact_ref));
        }
        remaining = &body[width..];
    }
    None
}

fn find_yaml_block(lines: &[&str]) -> Option<(usize, String)> {
    let mut index = 0;
    while index < lines.len() {
        let Some((marker, width, suffix)) = fence_prefix(lines[index]) else {
            index += 1;
            continue;
        };
        let info = suffix
            .trim_start_matches(is_plan_whitespace)
            .split(is_plan_whitespace)
            .next()
            .unwrap_or_default();
        let body_start = index + 1;
        let end = body_start
            + lines[body_start..]
                .iter()
                .position(|line| closes_fence(fence_prefix(line), marker, width))?;
        if info.eq_ignore_ascii_case("yaml") || info.eq_ignore_ascii_case("yml") {
            return Some((index, lines[body_start..end].join("\n")));
        }
        index = end + 1;
    }
    None
}

type Scalar = YamlShape<IgnoredAny, IgnoredAny>;
type OriginalItems = YamlShape<IgnoredAny, Vec<Scalar>>;
type DeferralMapping = YamlShape<DeferralFields, IgnoredAny>;

#[derive(Deserialize)]
struct DeferralFields {
    task_ref: Option<Scalar>,
    reason: Option<Scalar>,
    owner: Option<Scalar>,
    original_acceptance_items: Option<OriginalItems>,
}

struct DeferralWrapper(Option<DeferralFields>);

impl<'de> Deserialize<'de> for DeferralWrapper {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(WrapperVisitor)
    }
}

struct WrapperVisitor;

impl<'de> Visitor<'de> for WrapperVisitor {
    type Value = DeferralWrapper;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a single deferral mapping")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let Some(key) = map.next_key::<String>()? else {
            return Ok(DeferralWrapper(None));
        };
        let mut fields = if key == "deferral" {
            match map.next_value::<DeferralMapping>()? {
                YamlShape::Mapping(fields) => Some(fields),
                _ => None,
            }
        } else {
            map.next_value::<IgnoredAny>()?;
            None
        };
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {
            fields = None;
        }
        Ok(DeferralWrapper(fields))
    }
}

/// Retain the input shape for diagnostics. Only expected collections get a typed payload.
enum YamlShape<M, S> {
    Mapping(M),
    Sequence(S),
    Text(String),
    Boolean(bool),
    OtherScalar(Option<String>),
}

impl<'de, M: Deserialize<'de>, S: Deserialize<'de>> Deserialize<'de> for YamlShape<M, S> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ShapeVisitor(PhantomData))
    }
}

struct ShapeVisitor<M, S>(PhantomData<(M, S)>);

impl<'de, M: Deserialize<'de>, S: Deserialize<'de>> Visitor<'de> for ShapeVisitor<M, S> {
    type Value = YamlShape<M, S>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a deferral value")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        M::deserialize(MapAccessDeserializer::new(map)).map(YamlShape::Mapping)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        S::deserialize(SeqAccessDeserializer::new(seq)).map(YamlShape::Sequence)
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(YamlShape::Text(value.to_owned()))
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(YamlShape::Boolean(value))
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(YamlShape::OtherScalar(
            (value != 0).then(|| value.to_string()),
        ))
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(YamlShape::OtherScalar(
            (value != 0).then(|| value.to_string()),
        ))
    }

    fn visit_f64<E: Error>(self, value: f64) -> Result<Self::Value, E> {
        Ok(YamlShape::OtherScalar(
            (value != 0.0).then(|| value.to_string()),
        ))
    }

    fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
        Ok(YamlShape::OtherScalar(None))
    }
}

fn required_scalar(field: Option<Scalar>) -> Result<String, DetailError> {
    match field {
        Some(YamlShape::Text(text) | YamlShape::OtherScalar(Some(text))) if !text.is_empty() => {
            Ok(text)
        }
        Some(YamlShape::Boolean(true)) => Ok("True".into()),
        Some(YamlShape::Mapping(_) | YamlShape::Sequence(_)) => {
            Err(DetailError::InvalidDeferralField)
        }
        _ => Err(DetailError::MissingDeferralFields),
    }
}

fn original_ids(field: Option<OriginalItems>) -> Result<Vec<String>, DetailError> {
    let items = match field {
        Some(YamlShape::Sequence(items)) if !items.is_empty() => items,
        Some(YamlShape::Sequence(_) | YamlShape::OtherScalar(None) | YamlShape::Boolean(false))
        | None => {
            return Err(DetailError::MissingDeferralFields);
        }
        Some(YamlShape::Text(text)) if text.is_empty() => {
            return Err(DetailError::MissingDeferralFields);
        }
        _ => return Err(DetailError::InvalidOriginalAcceptanceItems),
    };
    items
        .into_iter()
        .map(|value| {
            if let YamlShape::Text(text) = value {
                let id = text.trim_matches(is_plan_whitespace);
                if is_dotted_id(id) {
                    return Ok(id.to_owned());
                }
            }
            Err(DetailError::InvalidOriginalAcceptanceItems)
        })
        .collect()
}

fn parse_deferral(raw_block: String) -> Result<PlanDeferral, DetailError> {
    // The caller already holds the local agent-authored plan. Decode only its typed
    // fields, skipping unused subtrees. This data grants no authority; the pinned
    // decoder bounds nesting and alias traversals, including aliases in the ID list.
    let document: YamlShape<DeferralWrapper, IgnoredAny> =
        serde_yaml::from_str(&raw_block).map_err(|_| DetailError::InvalidDeferralYaml)?;
    let YamlShape::Mapping(DeferralWrapper(fields)) = document else {
        return Err(DetailError::InvalidDeferralMapping);
    };
    let fields = fields.ok_or(DetailError::InvalidDeferralWrapper)?;
    Ok(PlanDeferral {
        task_ref: required_scalar(fields.task_ref)?,
        reason: required_scalar(fields.reason)?,
        owner: required_scalar(fields.owner)?,
        original_acceptance_ids: original_ids(fields.original_acceptance_items)?,
        raw_block,
    })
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

pub(crate) fn split_plan_lines(text: &str) -> Vec<&str> {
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
            if closes_fence(fence, marker, width) {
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

fn closes_fence(candidate: Option<(u8, usize, &str)>, marker: u8, width: usize) -> bool {
    candidate.is_some_and(|(candidate, length, suffix)| {
        candidate == marker && length >= width && suffix.chars().all(is_plan_whitespace)
    })
}

pub(crate) fn is_plan_whitespace(character: char) -> bool {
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
