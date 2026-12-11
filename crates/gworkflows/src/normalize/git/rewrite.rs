//! Validated `git apply` rewrites (`_normalization_apply_rewrite.py`).
//!
//! A literal `git apply <flags> <patch>` is classified from the patch bytes Gobby reads.
//! Rewriting it to read those same bytes from a quoted heredoc on stdin closes the window
//! in which another process could replace the patch file between the check and the apply.

use crate::event::SessionSource;
use crate::seams::{CheckoutReads, LocalProof, NodeCheckoutBackend};
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

/// Internal channel from the git classifier to the Bash normalizer. Never event data.
pub(crate) const VALIDATED_APPLY_TEXT: &str = "_validated_apply_text";
/// The event field that carries the validated `git apply` rewrite to the rule layer.
pub(crate) const APPLY_REWRITE_KEY: &str = "_validated_apply_command";
/// The patch file the hook read, published so read rules see the read.
pub(crate) const APPLY_READ_PATHS_KEY: &str = "canonical_read_file_paths";

pub(crate) static SIMPLE_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9_@%+=:,./-]+\z").expect("simple word pattern"));

/// Whether the provider runs the rewritten tool input a rule returns. A provider that
/// ignores the rewrite would run the command the CLI sent after its patch had been read.
pub(crate) fn applies_rewritten_input(source: Option<SessionSource>) -> bool {
    source == Some(SessionSource::Claude)
}

/// The words of a command that is exactly one literal `git apply`, or None. Words are
/// separated by single spaces; quoting, expansion, operators, redirection, the option
/// terminator and a stdin operand all fall outside the form.
pub(crate) fn simple_apply_words(command: &str) -> Option<Vec<String>> {
    let words: Vec<&str> = command.split(' ').collect();
    if words.len() < 3 || words[..2] != ["git", "apply"] || words.contains(&"--") {
        return None;
    }
    if words.last().is_some_and(|word| word.starts_with('-'))
        || !words.iter().all(|word| SIMPLE_WORD.is_match(word))
    {
        return None;
    }
    Some(words.into_iter().map(str::to_owned).collect())
}

/// The patch text when the checkout seam proves it one complete, strict UTF-8 patch
/// read from a regular file inside the root, else None.
pub(crate) fn read_validated_patch<B: NodeCheckoutBackend>(
    root: &Path,
    patch: &Path,
    reads: &CheckoutReads<'_, B>,
) -> Option<String> {
    match reads.validated_patch_bytes(root, patch) {
        LocalProof::Proven(raw) => String::from_utf8(raw).ok(),
        LocalProof::Unproven => None,
    }
}

/// `secrets.token_hex(8)`: 16 lowercase hex digits from the OS random source.
pub(crate) fn new_delimiter() -> String {
    use rand::RngCore as _;
    let mut bytes = [0_u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `git apply <flags> - <<'DELIM'` with the validated text as its heredoc body. The
/// quoted delimiter disables expansion inside the body. None when a body line would end
/// the heredoc early.
pub(crate) fn build_apply_rewrite(
    words: &[String],
    text: &str,
    delimiter: impl FnOnce() -> String,
) -> Option<String> {
    let delimiter = delimiter();
    if text.split('\n').any(|line| line == delimiter) {
        return None;
    }
    let flags = &words[..words.len().saturating_sub(1)];
    let marker = format!("<<'{delimiter}'");
    let head: Vec<&str> = flags
        .iter()
        .map(String::as_str)
        .chain(["-", marker.as_str()])
        .collect();
    Some(format!("{}\n{text}{delimiter}\n", head.join(" ")))
}
