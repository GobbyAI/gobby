const SEPARATOR: u16 = b'\\' as u16;
const VERBATIM: &[u16] = &[SEPARATOR, SEPARATOR, b'?' as u16, SEPARATOR];
const UNC: &[u16] = &[b'U' as u16, b'N' as u16, b'C' as u16, SEPARATOR];
const DRIVE_SEPARATOR: u16 = b':' as u16;

/// Return the ordinary drive or UNC spelling of a canonical Windows path in UTF-16.
/// The result only changes spelling. Callers establish filesystem identity separately.
pub fn ordinary_windows_path_spelling(canonical: &[u16]) -> Option<Vec<u16>> {
    let suffix = canonical.strip_prefix(VERBATIM)?;
    if let [drive, DRIVE_SEPARATOR, SEPARATOR, ..] = suffix
        && u8::try_from(*drive).is_ok_and(|letter| letter.is_ascii_alphabetic())
    {
        return Some(suffix.to_vec());
    }

    let unc = suffix.strip_prefix(UNC)?;
    let mut parts = unc.split(|unit| *unit == SEPARATOR);
    if parts.next()?.is_empty() || parts.next()?.is_empty() {
        return None;
    }
    let mut ordinary = Vec::with_capacity(2 + unc.len());
    ordinary.extend([SEPARATOR, SEPARATOR]);
    ordinary.extend_from_slice(unc);
    Some(ordinary)
}

#[cfg(test)]
mod tests;
