//! Bounded parsing of skill documents before persistence or delivery.

mod metadata;
mod yaml;

pub(crate) use yaml::export_frontmatter;

use std::fmt;

use serde_json::{Map, Value};

pub const MAX_SKILL_MD_BYTES: usize = 1024 * 1024;
pub const MAX_FRONTMATTER_BYTES: usize = 64 * 1024;
pub const MAX_YAML_ALIASES: usize = 20;

#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    SkillSize,
    Utf8,
    FrontmatterSize,
    Aliases,
    Frontmatter(String),
    Validation(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SkillSize => write!(
                formatter,
                "SKILL.md exceeds {MAX_SKILL_MD_BYTES} byte limit"
            ),
            Self::Utf8 => formatter.write_str("SKILL.md must be valid UTF-8"),
            Self::FrontmatterSize => write!(
                formatter,
                "YAML frontmatter exceeds {MAX_FRONTMATTER_BYTES} byte limit"
            ),
            Self::Aliases => write!(
                formatter,
                "YAML frontmatter exceeds {MAX_YAML_ALIASES} alias limit"
            ),
            Self::Frontmatter(message) | Self::Validation(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ParseError {}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedSkill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub version: Option<String>,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
    pub metadata: Option<Map<String, Value>>,
    pub always_apply: bool,
    pub internal: bool,
    pub injection_format: String,
    pub triggers: Option<Vec<String>>,
    pub audience: Option<metadata::Audience>,
    pub warnings: Vec<String>,
}

/// Python `parser.validate_runtime_metadata`: check `metadata.gobby.runtime` when the
/// metadata names one.
pub fn validate_runtime_metadata(metadata: &Map<String, Value>) -> Result<(), ParseError> {
    metadata::validate_runtime(metadata.get("gobby").and_then(|gobby| gobby.get("runtime")))
}

pub fn parse_skill(input: &[u8]) -> Result<ParsedSkill, ParseError> {
    let (skill, errors) = inspect_skill(input)?;
    if errors.is_empty() {
        Ok(skill)
    } else {
        Err(ParseError::Validation(errors.join("; ")))
    }
}

/// Decode a skill and report its specification violations separately from load errors.
///
/// # Errors
/// Returns an error when the document or its frontmatter cannot be decoded.
pub fn inspect_skill(input: &[u8]) -> Result<(ParsedSkill, Vec<String>), ParseError> {
    if input.len() > MAX_SKILL_MD_BYTES {
        return Err(ParseError::SkillSize);
    }
    let input = std::str::from_utf8(input).map_err(|_| ParseError::Utf8)?;
    let (yaml, body) = split_frontmatter(input)?;
    let frontmatter = match yaml::load(yaml)? {
        serde_yaml::Value::Null => Map::new(),
        value @ serde_yaml::Value::Mapping(_) => {
            match serde_json::to_value(value).map_err(|error| {
                ParseError::Frontmatter(format!("Invalid YAML in frontmatter: {error}"))
            })? {
                Value::Object(map) => map,
                _ => return Err(non_mapping()),
            }
        }
        _ => return Err(non_mapping()),
    };
    metadata::parse(frontmatter, trim(body))
}

/// Whether a name has the required lowercase, hyphen-separated skill slug form.
pub fn is_skill_slug(name: &str) -> bool {
    metadata::slug(name)
}

fn split_frontmatter(input: &str) -> Result<(&str, &str), ParseError> {
    let end = input
        .char_indices()
        .nth(MAX_FRONTMATTER_BYTES + 9)
        .map_or(input.len(), |(offset, _)| offset);
    let window = &input[..end];
    let missing = || {
        if input.starts_with("---") && end < input.len() {
            ParseError::FrontmatterSize
        } else {
            ParseError::Frontmatter(
                "Missing or invalid YAML frontmatter (must start with ---)".to_owned(),
            )
        }
    };
    let opening = window.find('\n').ok_or_else(missing)?;
    if window[..opening]
        .trim_end_matches('\r')
        .trim_end_matches([' ', '\t'])
        != "---"
    {
        return Err(missing());
    }
    let yaml_start = opening + 1;
    let mut offset = yaml_start;
    for line in window[yaml_start..].split_inclusive('\n') {
        if let Some(tail) = line.strip_prefix("---") {
            if offset - yaml_start > MAX_FRONTMATTER_BYTES {
                return Err(ParseError::FrontmatterSize);
            }
            let tail = tail.trim_start_matches([' ', '\t']);
            let tail = tail
                .strip_prefix("\r\n")
                .or_else(|| tail.strip_prefix('\n'))
                .unwrap_or(tail);
            let body_start = offset + line.len() - tail.len();
            return Ok((&input[yaml_start..offset], &input[body_start..]));
        }
        offset += line.len();
    }
    Err(missing())
}

fn non_mapping() -> ParseError {
    ParseError::Frontmatter("Frontmatter must be a YAML mapping".to_owned())
}

pub(crate) fn trim(text: &str) -> &str {
    text.trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '\u{1c}'..='\u{1f}'))
}
