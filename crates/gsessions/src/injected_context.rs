//! Removal of Gobby-injected context from transcript and summary text.

use std::sync::LazyLock;

use gobby_core::admission::py_strip;
use regex::Regex;
use serde_json::Value;

const BEGIN: &str = "<!-- gobby:injected-context:begin -->";
const END: &str = "<!-- gobby:injected-context:end -->";

static LEGACY_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*\*Injected by Gobby\b[^\n]*\*[ \t]*$")
        .expect("valid legacy marker pattern")
});
// Only the start of a match is used, so Python's lookaheads are matched as plain text.
static LEGACY_SECTION_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)\n[ \t]*\n[ \t]*#{1,6}[ \t]+[^\s\x1c-\x1f]|^[ \t]*#{3}[ \t]+Turn\b|^[-*_]{3,}[ \t]*$",
    )
    .expect("valid legacy section end pattern")
});
static LEGACY_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|\n)[ \t]*#{1,6}[ \t]+(?:Previous Session Context|Continuation Context)[ \t]*\n(?:[ \t]*\n)*\z",
    )
    .expect("valid legacy heading pattern")
});
static TRAILING_BLANKS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]+\n").expect("valid trailing blank pattern"));
static BLANK_LINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("valid blank line pattern"));

pub(crate) fn strip_injected_context(text: &str) -> String {
    if !text.contains(BEGIN) && !text.contains(END) && !text.contains("Injected by Gobby") {
        return text.to_owned();
    }
    let text = strip_legacy_blocks(strip_sentinel_blocks(text));
    let text = TRAILING_BLANKS.replace_all(&text, "\n");
    py_strip(&BLANK_LINES.replace_all(&text, "\n\n")).to_owned()
}

/// Strip every string inside `value`, leaving object keys alone.
pub(crate) fn strip_injected_value(value: &mut Value) {
    match value {
        Value::String(text) => *text = strip_injected_context(text),
        Value::Array(items) => items.iter_mut().for_each(strip_injected_value),
        Value::Object(fields) => fields.values_mut().for_each(strip_injected_value),
        _ => {}
    }
}

fn strip_sentinel_blocks(text: &str) -> String {
    let mut kept = String::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        let begin = rest.find(BEGIN);
        // An end marker with no begin marker before it closes a block whose start was cut off.
        if let Some(end) = rest
            .find(END)
            .filter(|end| begin.is_none_or(|begin| *end < begin))
        {
            kept.clear();
            cursor += end + END.len();
            continue;
        }
        let Some(begin) = begin else {
            kept.push_str(rest);
            break;
        };
        kept.push_str(&rest[..begin]);
        let body = begin + BEGIN.len();
        let Some(end) = rest[body..].find(END) else {
            break;
        };
        let starts_line = text[..cursor + begin].ends_with('\n');
        cursor += body + end + END.len();
        if starts_line && text[cursor..].starts_with('\n') {
            cursor += 1;
        }
    }
    kept
}

fn strip_legacy_blocks(mut text: String) -> String {
    while let Some(marker) = LEGACY_MARKER.find(&text) {
        let start = LEGACY_HEADING
            .find(&text[..marker.start()])
            .map_or(marker.start(), |heading| {
                heading.start() + usize::from(heading.as_str().starts_with('\n'))
            });
        let end = LEGACY_SECTION_END
            .find_at(&text, marker.end())
            .map_or(text.len(), |section| section.start());
        text.replace_range(start..end, "");
    }
    text
}
