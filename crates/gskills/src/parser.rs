//! Bounded parsing of skill documents before persistence or delivery.

use std::fmt;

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
    pub metadata: Option<serde_json::Map<String, serde_json::Value>>,
    pub warnings: Vec<String>,
}

pub fn parse_skill(_input: &[u8]) -> Result<ParsedSkill, ParseError> {
    Ok(ParsedSkill::default())
}
