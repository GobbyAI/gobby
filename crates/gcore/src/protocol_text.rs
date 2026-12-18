//! Visible-text cleanup for inline protocol wrapper tags.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

const WRAPPER_TAGS: &str = "proposed_plan|proposed_implementation|search_quality_reflection";

static INLINE_WRAPPER: LazyLock<Regex> = LazyLock::new(|| {
    let tags = WRAPPER_TAGS.replace('i', "[iİı]");
    Regex::new(&format!(r"(?i)</?(?:{tags})(?:[\s\x1c-\x1f][^>]*)?>"))
        .expect("valid inline wrapper pattern")
});
static BLANK_LINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("valid blank line pattern"));

/// Remove inline wrapper tags, paired or not, and collapse the blank lines they leave.
pub fn sanitize_visible(text: &str) -> Cow<'_, str> {
    if !text.contains('<') {
        return Cow::Borrowed(text);
    }
    let plain = INLINE_WRAPPER.replace_all(text, "");
    Cow::Owned(BLANK_LINES.replace_all(&plain, "\n\n").into_owned())
}
