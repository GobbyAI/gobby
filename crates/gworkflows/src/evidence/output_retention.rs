//! Retention of a validation run's output recovered from a later read or monitor receipt.
//!
//! Ports src/gobby/tasks/transcript_background.py:34-54 (`deliver_output`, its output half).

/// Appended recovered output keeps at most this many characters (`_MAX_RECOVERED_CHARS`).
pub const MAX_RECOVERED_CHARS: usize = 64_000;

/// The run's output and truncation flag after one recovered delivery.
///
/// Appending joins the prior output and `text` with a newline, keeps the first
/// [`MAX_RECOVERED_CHARS`] characters (code points, as Python slices), and stays truncated
/// when the prior output was, the delivery was, or the join exceeded the bound. A missing
/// prior output or text joins as empty. Replacing takes `text` and the delivery's own flag as
/// given, so a missing text leaves no output and an earlier truncation is dropped.
pub fn deliver_output(
    prior: Option<&str>,
    prior_truncated: bool,
    text: Option<&str>,
    truncated: bool,
    appends: bool,
) -> (Option<String>, bool) {
    if !appends {
        return (text.map(str::to_owned), truncated);
    }
    let mut joined = String::from(prior.unwrap_or(""));
    joined.push('\n');
    joined.push_str(text.unwrap_or(""));
    let over = match joined.char_indices().nth(MAX_RECOVERED_CHARS) {
        Some((cut, _)) => {
            joined.truncate(cut);
            true
        }
        None => false,
    };
    (Some(joined), prior_truncated || truncated || over)
}
