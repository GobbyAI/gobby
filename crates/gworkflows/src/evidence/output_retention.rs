//! Retention of a validation run's output recovered from a later read or monitor receipt.
//!
//! Ports src/gobby/tasks/transcript_background.py:34-54 (`deliver_output`, its output half).

/// The run's output and truncation flag after one recovered delivery.
///
/// Appending joins the prior output and `text` with a newline and keeps the whole join (D33:
/// Python keeps its first 64,000 code points); it stays truncated when the prior output was or
/// the delivery was. A missing prior output or text joins as empty. Replacing takes `text` and
/// the delivery's own flag as given, so a missing text leaves no output and an earlier
/// truncation is dropped.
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
    let joined = format!("{}\n{}", prior.unwrap_or(""), text.unwrap_or(""));
    (Some(joined), prior_truncated || truncated)
}
