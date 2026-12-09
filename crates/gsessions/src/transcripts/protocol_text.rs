use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::LazyLock;

use gobby_core::admission::{is_py_space, py_strip};
use regex::{Captures, Match, Regex};
use serde_json::{Map, Value, json};

const TOOL_TAGS: &str = concat!(
    "system-reminder|task-notification|local-command-caveat|local-command-stdout|command-name|",
    "command-args|command-message|hook_context|hook-context|antml_thinking|antml_function_calls|",
    "antml_invoke|environment_context|skill|permissions instructions|permission instructions|",
    "collaboration_mode|turn_aborted|system_instructions|instructions|skills_instructions|",
    "plugins_instructions|plugin_instructions|apps_instructions|recommended_plugins"
);
const WRAPPER_TAGS: &str = "proposed_plan|proposed_implementation|search_quality_reflection";

static TOOL_TAG: LazyLock<Regex> = LazyLock::new(|| {
    let tags = TOOL_TAGS.replace('i', "[iİı]");
    Regex::new(&format!(
        r"(?i)<(?P<closing>/)?(?P<tag>{tags})(?P<attrs>[\s\x1c-\x1f][^>]*)?>"
    ))
    .expect("valid protocol tag pattern")
});
static CODE_SPAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)```(?:.*?```|.*\z)|`[^`\n]*(?:`|\n?\z)").expect("valid protected span pattern")
});
static INLINE_WRAPPER: LazyLock<Regex> = LazyLock::new(|| {
    let tags = WRAPPER_TAGS.replace('i', "[iİı]");
    Regex::new(&format!(r"(?i)</?(?:{tags})(?:[\s\x1c-\x1f][^>]*)?>"))
        .expect("valid inline wrapper pattern")
});
static CHILD_OPEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\s\x1c-\x1f]*<([\p{L}\p{N}_:-]+)>").expect("valid protocol child pattern")
});
static ATTRIBUTES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([:\p{L}\p{N}_-]+)[\s\x1c-\x1f]*=[\s\x1c-\x1f]*(?:"([^"]*)"|'([^']*)')"#)
        .expect("valid protocol attribute pattern")
});
static BOOTSTRAP_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\A[\s\x1c-\x1f]*(?:#[\s\x1c-\x1f]*)?(?:AGENTS\.md [iİı]nstruct[iİı]ons for\b|System [iİı]nstruct[iİı]ons\b|Gobby Sess[iİı]on ID:)")
        .expect("valid bootstrap prefix pattern")
});
static BOOTSTRAP_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\A[\s\x1c-\x1f]{0,3}(?:#{1,6}[\s\x1c-\x1f]+)?(?P<heading>[^:#]+):?[\s\x1c-\x1f]*\z",
    )
    .expect("valid bootstrap heading pattern")
});
static BLANK_LINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n{3,}").expect("valid blank line pattern"));

const HIGH_SIGNAL: [&str; 7] = [
    "platform context",
    "capabilities",
    "lifecycle model",
    "personality",
    "interaction style",
    "final answer instructions",
    "intermediary updates",
];
const OTHER_HEADINGS: [&str; 7] = [
    "behavior",
    "role",
    "values",
    "general",
    "tools",
    "working with the user",
    "formatting rules",
];

pub(super) enum Segment {
    Text(String),
    Protocol(Value),
}

pub(super) fn is_instruction_dump(text: &str) -> bool {
    let text = py_strip(text);
    if text
        .to_lowercase()
        .replace('ſ', "s")
        .starts_with("<user_instructions>")
        || looks_like_bootstrap(text)
    {
        return true;
    }
    let mut protocol = false;
    for segment in segments(text, 0) {
        match segment {
            Segment::Text(text) if !py_strip(&text).is_empty() => return false,
            Segment::Protocol(tool) => protocol |= tool.is_object(),
            _ => {}
        }
    }
    protocol
}

pub(super) fn sanitize_visible(text: &str) -> Cow<'_, str> {
    if !text.contains('<') {
        return Cow::Borrowed(text);
    }
    let plain = INLINE_WRAPPER.replace_all(text, "");
    Cow::Owned(BLANK_LINES.replace_all(&plain, "\n\n").into_owned())
}

pub(super) fn looks_like_bootstrap(text: &str) -> bool {
    let text = py_strip(text);
    if text.is_empty() {
        return false;
    }
    if BOOTSTRAP_PREFIX.is_match(text) {
        return true;
    }
    let headings: HashSet<_> = text
        .split([
            '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
        ])
        .filter_map(|line| {
            Some(
                py_strip(
                    BOOTSTRAP_HEADING
                        .captures(py_strip(line))?
                        .name("heading")?
                        .as_str(),
                )
                .to_lowercase(),
            )
        })
        .filter(|heading| {
            HIGH_SIGNAL.contains(&heading.as_str()) || OTHER_HEADINGS.contains(&heading.as_str())
        })
        .collect();
    headings.len() >= 3
        || (headings.len() >= 2
            && headings
                .iter()
                .any(|heading| HIGH_SIGNAL.contains(&heading.as_str())))
}

fn first_text_close<'a>(content: &'a str, tag: &str) -> Option<(&'a str, usize)> {
    for (start, _) in content.match_indices("</") {
        let after = &content[start + 2..];
        if let Some(rest) = after.strip_prefix(tag)
            && let Some(remainder) = rest.trim_start_matches(is_py_space).strip_prefix('>')
        {
            return Some((&content[..start], content.len() - remainder.len()));
        }
    }
    None
}

fn protocol_payload(content: &str, depth: usize) -> Value {
    let content = py_strip(content);
    if content.is_empty() || !content.contains('<') || depth >= 50 {
        return content.into();
    }
    let mut parsed = Map::new();
    let mut remainder = content;
    while let Some(open) = CHILD_OPEN.captures(remainder) {
        let (Some(matched), Some(tag)) = (open.get(0), open.get(1)) else {
            break;
        };
        if matched.start() != 0 {
            break;
        }
        let following = &remainder[matched.end()..];
        let Some((body, end)) = first_text_close(following, tag.as_str()) else {
            break;
        };
        let value = protocol_payload(body, depth + 1);
        match parsed.entry(tag.as_str()) {
            serde_json::map::Entry::Vacant(entry) => {
                entry.insert(value);
            }
            serde_json::map::Entry::Occupied(mut entry) => match entry.get_mut() {
                Value::Array(values) => values.push(value),
                first => *first = Value::Array(vec![std::mem::take(first), value]),
            },
        }
        remainder = &following[end..];
    }
    if !parsed.is_empty() && py_strip(remainder).is_empty() {
        Value::Object(parsed)
    } else {
        content.into()
    }
}

fn matching_close<'a>(
    content: &'a str,
    from: usize,
    tag: &str,
    protected: &[Range<usize>],
) -> Option<Match<'a>> {
    let mut depth = 1;
    for candidate in TOOL_TAG.captures_iter(&content[from..]) {
        let matched = candidate.get(0)?;
        let absolute = from + matched.start();
        if is_protected(absolute, protected)
            || candidate.name("tag")?.as_str().to_lowercase() != tag
        {
            continue;
        }
        if candidate.name("closing").is_some() {
            depth -= 1;
            if depth == 0 {
                return TOOL_TAG.find_at(content, absolute);
            }
        } else {
            depth += 1;
        }
    }
    None
}

fn is_protected(index: usize, protected: &[Range<usize>]) -> bool {
    protected
        .get(protected.partition_point(|range| range.end <= index))
        .is_some_and(|range| range.contains(&index))
}

fn push_text(segments: &mut Vec<Segment>, text: &str, source_index: usize, ordinal: &mut usize) {
    if py_strip(text).is_empty() {
        return;
    }
    if looks_like_bootstrap(text) {
        *ordinal += 1;
        segments.push(protocol_segment(
            "system_instructions",
            text,
            "",
            source_index,
            *ordinal,
        ));
    } else {
        segments.push(Segment::Text(text.into()));
    }
}

pub(super) fn protocol_segment(
    tag: &str,
    body: &str,
    attrs: &str,
    source_index: usize,
    ordinal: usize,
) -> Segment {
    let tag = tag.to_lowercase();
    let attributes: Map<_, _> = ATTRIBUTES
        .captures_iter(attrs)
        .filter_map(|capture| {
            let key = capture.get(1)?.as_str();
            let value = capture.get(2).or_else(|| capture.get(3))?.as_str();
            Some((key.into(), value.into()))
        })
        .collect();
    let mut arguments = Map::from_iter([("tag".into(), tag.as_str().into())]);
    if !attributes.is_empty() {
        arguments.insert("attributes".into(), Value::Object(attributes));
    }
    let content = protocol_payload(body, 0);
    let kind = if content.is_object() || content.is_array() {
        "json"
    } else {
        "text"
    };
    Segment::Protocol(json!({
        "id": format!("protocol-{source_index}-{ordinal}"),
        "tool_name": "protocol_context",
        "server_name": "builtin",
        "tool_type": "protocol",
        "arguments": arguments,
        "result": {"content": content, "kind": kind, "metadata": {"protocol_tag": tag}},
        "status": "completed",
    }))
}

fn matched_tag<'a>(capture: &Captures<'a>) -> Option<(Match<'a>, Match<'a>, &'a str)> {
    let matched = capture.get(0)?;
    let tag = capture.name("tag")?;
    let attrs = capture.name("attrs").map_or("", |attrs| attrs.as_str());
    Some((matched, tag, attrs))
}

pub(super) fn segments(content: &str, source_index: usize) -> Vec<Segment> {
    if !content.contains('<') && !looks_like_bootstrap(content) {
        return if content.is_empty() {
            Vec::new()
        } else {
            vec![Segment::Text(content.into())]
        };
    }
    let mut segments = Vec::new();
    let protected: Vec<_> = CODE_SPAN
        .find_iter(content)
        .map(|matched| matched.range())
        .collect();
    let mut ordinal = 0;
    let mut cursor = 0;
    let mut last_end = 0;
    while let Some(capture) = TOOL_TAG.captures_at(content, cursor) {
        let Some((open, tag, attrs)) = matched_tag(&capture) else {
            break;
        };
        cursor = open.end();
        if capture.name("closing").is_some() || is_protected(open.start(), &protected) {
            continue;
        }
        let Some(close) = matching_close(
            content,
            open.end(),
            &tag.as_str().to_lowercase(),
            &protected,
        ) else {
            continue;
        };
        let visible = sanitize_visible(&content[last_end..open.start()]);
        push_text(
            &mut segments,
            visible.trim_end_matches(is_py_space),
            source_index,
            &mut ordinal,
        );
        ordinal += 1;
        segments.push(protocol_segment(
            tag.as_str(),
            &content[open.end()..close.start()],
            attrs,
            source_index,
            ordinal,
        ));
        cursor = close.end();
        last_end = cursor;
    }
    let trailing = sanitize_visible(&content[last_end..]);
    push_text(
        &mut segments,
        trailing.trim_start_matches(is_py_space),
        source_index,
        &mut ordinal,
    );
    if segments.is_empty() {
        push_text(
            &mut segments,
            &sanitize_visible(content),
            source_index,
            &mut 0,
        );
    }
    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_tag_requires_whitespace_or_bracket() {
        assert!(is_instruction_dump(
            "<SYSTEM-REMINDER\u{85}kind='λ'>x</system-reminder>"
        ));
        assert!(!is_instruction_dump(
            "<system-reminder-extra>x</system-reminder-extra>"
        ));
    }

    #[test]
    fn code_spans_keep_protocol_examples_visible() {
        assert!(!is_instruction_dump(
            "```\n<system-reminder>x</system-reminder>\n```\n"
        ));
        assert!(!is_instruction_dump(
            "`<system-reminder>x</system-reminder>\n"
        ));
        assert!(is_instruction_dump(
            "<system-reminder>x</system-reminder>\n"
        ));
    }

    #[test]
    fn inline_wrapper_requires_whitespace_or_bracket() {
        assert_eq!(
            sanitize_visible("<PROPOSED_PLAN\u{85}kind='λ'>plan</proposed_plan>"),
            "plan"
        );
        assert_eq!(
            sanitize_visible("<proposed_plan_suffix>plan"),
            "<proposed_plan_suffix>plan"
        );
    }

    #[test]
    fn child_payload_closes_with_same_case_sensitive_name() {
        assert_eq!(
            protocol_payload("<λ:x>one\ntwo</λ:x\u{85}><λ:x>three</λ:x>", 0),
            json!({"λ:x": ["one\ntwo", "three"]})
        );
        assert_eq!(protocol_payload("<X>text</x>", 0), json!("<X>text</x>"));
    }

    #[test]
    fn attribute_pattern_accepts_quoted_unicode_keys() {
        let capture = ATTRIBUTES.captures("λ:x\u{85}= 'α'").unwrap();
        assert_eq!(capture.get(1).unwrap().as_str(), "λ:x");
        assert_eq!(capture.get(3).unwrap().as_str(), "α");
        assert!(!ATTRIBUTES.is_match("λ:x=α"));
    }

    #[test]
    fn bootstrap_prefix_is_case_insensitive_and_anchored() {
        assert!(looks_like_bootstrap("#\u{85}AGENTS.md İNSTRUCTIONS FOR\n"));
        assert!(!looks_like_bootstrap("example AGENTS.md instructions for"));
    }

    #[test]
    fn bootstrap_headings_require_enough_distinct_signals() {
        assert!(looks_like_bootstrap(
            "## LifeCycle Model:\n## Working with the user\n"
        ));
        assert!(!looks_like_bootstrap("## Tools:\n## Tools\n"));
    }

    #[test]
    fn visible_blank_lines_collapse_after_markup() {
        assert_eq!(
            sanitize_visible("a\n\n\n<proposed_plan>b</proposed_plan>\n"),
            "a\n\nb\n"
        );
        assert_eq!(sanitize_visible("a\n\n\nb"), "a\n\n\nb");
    }
}
