//! Dormant ZIP snapshot reader for Skills acquisition.

use std::collections::BTreeMap;
use std::io::{Read, Seek};

use gobby_core::domain_error::{DomainError, DomainErrorClass};

use crate::parser::ParsedSkill;

/// A selected skill document and its UTF-8 companions, keyed relative to the skill root.
#[derive(Debug)]
pub struct ZipSkill {
    pub path: String,
    pub skill: ParsedSkill,
    pub files: BTreeMap<String, String>,
}

/// Read selected skill snapshots without publishing any files.
pub fn read_zip(
    _source: impl Read + Seek,
    _internal_path: Option<&str>,
    _load_all: bool,
) -> Result<Vec<ZipSkill>, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Skills ZIP snapshots are unavailable",
    ))
}
