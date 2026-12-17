//! Capability catalog input for skill resolution (`load_capability_catalog`).

use std::collections::HashMap;

use super::{Catalog, SkillInterceptionError};

/// The validated text of the catalog bundled with the skill in `folder`. Every reference
/// it names must be among that skill's files.
///
/// `files` holds bundled content keyed `skills/<folder>/<path>`.
pub fn load_catalog<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    folder: &str,
) -> Result<&'a str, SkillInterceptionError> {
    let prefix = format!("skills/{folder}/");
    let files: HashMap<&str, &'a [u8]> = files
        .into_iter()
        .filter_map(|(name, bytes)| Some((name.strip_prefix(&prefix)?, bytes)))
        .collect();
    let text = files
        .get("catalog.json")
        .and_then(|bytes| std::str::from_utf8(bytes).ok());
    let catalog = Catalog::parse(text)?;
    let complete = catalog.capabilities.iter().all(|capability| {
        files.contains_key(capability.overview.as_str())
            && capability
                .topics
                .iter()
                .all(|topic| files.contains_key(topic.path.as_str()))
    });
    text.filter(|_| complete)
        .ok_or(SkillInterceptionError::Unavailable)
}

#[cfg(test)]
mod tests;
