//! Requests for the plain memory read service.

use serde::Deserialize;

use crate::store::MemoryType;

#[derive(Clone, Copy)]
pub(crate) enum ReadTool {
    List,
    Search,
    Stats,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Filters {
    pub memory_type: Option<String>,
    pub tags_all: Option<Vec<String>>,
    pub tags_any: Option<Vec<String>>,
    pub tags_none: Option<Vec<String>>,
}

impl Filters {
    pub fn memory_type(&self) -> Result<Option<MemoryType>, String> {
        let Some(value) = self.memory_type.as_deref() else {
            return Ok(None);
        };
        let memory_type = match value {
            "fact" => MemoryType::Fact,
            "preference" => MemoryType::Preference,
            "pattern" => MemoryType::Pattern,
            "context" => MemoryType::Context,
            _ => {
                return Err(format!(
                    "Invalid memory_type {}; expected one of: fact, preference, pattern, context",
                    string_repr(value),
                ));
            }
        };
        Ok(Some(memory_type))
    }

    pub fn all(&self) -> &[String] {
        self.tags_all.as_deref().unwrap_or_default()
    }

    pub fn any(&self) -> &[String] {
        self.tags_any.as_deref().unwrap_or_default()
    }

    pub fn none(&self) -> &[String] {
        self.tags_none.as_deref().unwrap_or_default()
    }
}

#[derive(Deserialize)]
#[serde(default)]
pub(super) struct ListRequest {
    #[serde(flatten)]
    pub filters: Filters,
    pub limit: i64,
}

impl Default for ListRequest {
    fn default() -> Self {
        Self {
            filters: Filters::default(),
            limit: 50,
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
pub(super) struct SearchRequest {
    #[serde(flatten)]
    pub filters: Filters,
    pub query: Option<String>,
    pub limit: i64,
    pub min_score: f64,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            filters: Filters::default(),
            query: None,
            limit: 10,
            min_score: 0.0,
        }
    }
}

// Python's string repr chooses double quotes only to avoid escaping a single quote.
fn string_repr(value: &str) -> String {
    use std::fmt::Write as _;
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::from(quote);
    for ch in value.chars() {
        match ch {
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\\' => result.push_str("\\\\"),
            ch if ch == quote => {
                result.push('\\');
                result.push(ch);
            }
            ch if ch.is_control() => {
                let code = u32::from(ch);
                if code <= 0xff {
                    let _ = write!(result, "\\x{code:02x}");
                } else {
                    let _ = write!(result, "\\u{code:04x}");
                }
            }
            ch => result.push(ch),
        }
    }
    result.push(quote);
    result
}
