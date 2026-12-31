use std::{
    collections::{HashMap, hash_map::Entry},
    path::Path,
    sync::LazyLock,
};

use regex::Regex;

use crate::document::{
    PlanArtifactKind, PlanDecodingError, PlanIdentityError, PlanKind, PlanManifestError,
    PlanManifestInvariantError, PlanOutlineError, PlanSection, PlanSectionDetailError,
    PlanSectionDetails, PlanSectionKind, collect_draft_manifest, collect_section_details,
    collect_section_outline, compute_fence_mask, decode_plan, resolve_plan_identity,
    validate_manifest_invariants,
};

static CATEGORY_ANNOTATION: LazyLock<Regex> = LazyLock::new(|| {
    // Python's case-insensitive ASCII letter range also matches these four characters.
    Regex::new(r"\[(?i:category):[\s\x1c-\x1f]*[a-zA-Z_İıſK]+\]")
        .expect("valid category annotation pattern")
});
static DEPENDENCY_ANNOTATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i:\(depends:[\s\x1c-\x1f]*[^)]+\))")
        .expect("valid dependency annotation pattern")
});

#[derive(Debug, PartialEq, Eq)]
pub struct PlanStructure<'a> {
    pub plan_id: &'a str,
    /// Private, so that only the parser sets the numbers, which become JSON object keys.
    phases: Vec<(&'a str, String)>,
    pub deliverable_count: usize,
    /// Acceptance details of the accepted deliverable sections.
    pub details: PlanSectionDetails<'a>,
    /// The decoded plan lines, the input to semantic lint.
    pub lines: Vec<&'a str>,
    /// Every outlined section in document order, the input to semantic lint.
    pub sections: Vec<PlanSection<'a>>,
    /// Whether the plan has a task manifest, which makes consumer coverage blocking.
    pub has_manifest_entries: bool,
}

impl PlanStructure<'_> {
    /// Phase numbers, as ASCII digits without leading zeros, and titles in document order. A
    /// repeated number keeps its first place and takes the last title.
    #[must_use]
    pub fn phases(&self) -> &[(&str, String)] {
        &self.phases
    }
}

#[derive(Debug)]
pub enum PlanStructureError<'a> {
    Decode(PlanDecodingError),
    UnclosedFence {
        line: usize,
    },
    Identity(PlanIdentityError<'a>),
    Outline(PlanOutlineError<'a>),
    Detail(PlanSectionDetailError<'a>),
    Manifest(PlanManifestError),
    ManifestInvariant(PlanManifestInvariantError),
    MissingPlanId {
        line: usize,
    },
    NoDeliverables,
    NoPhases,
    InvalidTestArtifact {
        line: usize,
        item_id: &'a str,
        /// Untrusted plan text. Escape it when rendering diagnostics.
        reference: String,
    },
}

pub(crate) struct ImplementationDraft<'a> {
    pub source_hash: String,
    pub lines: Vec<&'a str>,
    pub sections: Vec<PlanSection<'a>>,
    pub details: PlanSectionDetails<'a>,
    plan_id: Option<&'a str>,
    identity_line: usize,
    has_manifest_entries: bool,
}

/// Parse the structural facts shared by coverage and expansion validation.
pub(crate) fn parse_implementation_draft<'a>(
    path: &'a Path,
    bytes: &'a [u8],
    plan_id_override: Option<&'a str>,
) -> Result<ImplementationDraft<'a>, Vec<PlanStructureError<'a>>> {
    use PlanStructureError as Error;

    let source = decode_plan(bytes).map_err(|error| vec![Error::Decode(error)])?;
    let lines = &source.lines;
    let kind = PlanKind::Implementation;
    let identity = resolve_plan_identity(path, lines, plan_id_override, kind);
    let outline = collect_section_outline(lines, kind);
    let mut details = collect_section_details(lines, kind);
    let manifest = collect_draft_manifest(lines, kind);
    let invariants =
        validate_manifest_invariants(&manifest.entries, &outline, &details, identity.plan_id);

    let mut errors = Vec::new();
    if let (_, Some(line)) = compute_fence_mask(lines) {
        errors.push(Error::UnclosedFence { line });
    }
    errors.extend(identity.error.map(Error::Identity));
    // Python reports outline and section errors in one pass over the headings.
    let heading_lines: HashMap<_, _> = outline
        .sections
        .iter()
        .map(|section| (section.section_id, section.source_span.0))
        .collect();
    let mut by_heading: Vec<_> = outline
        .errors
        .into_iter()
        .map(|error| (error.line(), Error::Outline(error)))
        .collect();
    by_heading.extend(
        std::mem::take(&mut details.errors)
            .into_iter()
            .map(|error| (heading_lines[error.section_id], Error::Detail(error))),
    );
    by_heading.sort_by_key(|&(heading_line, _)| heading_line);
    errors.extend(by_heading.into_iter().map(|(_, error)| error));
    errors.extend(manifest.errors.into_iter().map(Error::Manifest));
    errors.extend(invariants.into_iter().map(Error::ManifestInvariant));
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(ImplementationDraft {
        source_hash: source.source_hash,
        lines: source.lines,
        sections: outline.sections,
        details,
        plan_id: identity
            .plan_id
            .filter(|_| !identity.missing_implementation_id),
        identity_line: identity.source_line,
        has_manifest_entries: !manifest.entries.is_empty(),
    })
}

/// Run the structural stage of implementation plan draft validation on supplied bytes.
pub fn validate_implementation_structure<'a>(
    path: &'a Path,
    bytes: &'a [u8],
    plan_id_override: Option<&'a str>,
) -> Result<PlanStructure<'a>, Vec<PlanStructureError<'a>>> {
    use PlanStructureError as Error;

    let draft = parse_implementation_draft(path, bytes, plan_id_override)?;
    let Some(plan_id) = draft.plan_id else {
        return Err(vec![Error::MissingPlanId {
            line: draft.identity_line,
        }]);
    };

    let deliverable_count = draft
        .sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deliverable)
        .count();
    if deliverable_count == 0 {
        return Err(vec![Error::NoDeliverables]);
    }
    let mut phases: Vec<(&str, String)> = Vec::new();
    let mut places: HashMap<&str, usize> = HashMap::new();
    for section in &draft.sections {
        let Some(number) = phase_number(section.section_id) else {
            continue;
        };
        let title = clean_phase_title(section.title);
        match places.entry(number) {
            Entry::Occupied(place) => phases[*place.get()].1 = title,
            Entry::Vacant(place) => {
                place.insert(phases.len());
                phases.push((number, title));
            }
        }
    }
    if phases.is_empty() {
        return Err(vec![Error::NoPhases]);
    }

    // Section details only supply acceptance items for accepted deliverables.
    for item in draft
        .details
        .sections
        .iter()
        .flat_map(|section| &section.acceptance_items)
    {
        if item.artifact_kind == PlanArtifactKind::Test
            && !is_qualified_test_reference(&item.artifact_ref)
        {
            return Err(vec![Error::InvalidTestArtifact {
                line: item.source_line,
                item_id: item.item_id,
                reference: item.artifact_ref.clone(),
            }]);
        }
    }
    Ok(PlanStructure {
        plan_id,
        phases,
        deliverable_count,
        details: draft.details,
        lines: draft.lines,
        sections: draft.sections,
        has_manifest_entries: draft.has_manifest_entries,
    })
}

fn is_qualified_test_reference(reference: &str) -> bool {
    let Some((path, symbol)) = reference.split_once("::") else {
        return false;
    };
    let symbol = symbol.trim_matches(is_contract_whitespace);
    let symbol = match symbol.as_bytes() {
        [first @ (b'\'' | b'"'), .., last] if first == last => {
            symbol[1..symbol.len() - 1].trim_matches(is_contract_whitespace)
        }
        _ => symbol,
    };
    !path.trim_matches(is_contract_whitespace).is_empty() && !symbol.is_empty()
}

fn phase_number(section_id: &str) -> Option<&str> {
    let digits = section_id.strip_prefix('P')?;
    if digits.is_empty() || !digits.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    let number = digits.trim_start_matches('0');
    Some(if number.is_empty() { "0" } else { number })
}

fn clean_phase_title(title: &str) -> String {
    let title = CATEGORY_ANNOTATION.replace_all(title, "");
    let title = DEPENDENCY_ANNOTATION.replace_all(&title, "");
    title
        .split(is_contract_whitespace)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_contract_whitespace(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\x1c'..='\x1f')
}
