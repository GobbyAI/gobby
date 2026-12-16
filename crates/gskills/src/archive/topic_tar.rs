use std::collections::BTreeMap;

use gobby_core::domain_error::{DomainError, DomainErrorClass};

/// Return the files under the selected GitHub Topic skill directory.
pub fn read_topic_tar(
    _compressed: &[u8],
    _skill_path: &str,
) -> Result<BTreeMap<String, Vec<u8>>, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "GitHub Topic TAR reader unavailable",
    ))
}
