//! Capability catalog input for skill resolution (`load_capability_catalog`).

use super::{Catalog, SkillInterceptionError};

/// The validated text of the catalog bundled with the skill in `folder`.
///
/// `files` holds bundled content keyed `skills/<folder>/<path>`.
pub fn load_catalog<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    folder: &str,
) -> Result<&'a str, SkillInterceptionError> {
    let key = format!("skills/{folder}/catalog.json");
    let text = files
        .into_iter()
        .find(|(name, _)| *name == key)
        .and_then(|(_, bytes)| std::str::from_utf8(bytes).ok());
    Catalog::parse(text)?;
    text.ok_or(SkillInterceptionError::Unavailable)
}

#[cfg(test)]
mod tests;
