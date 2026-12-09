//! `Json::parse` admits at most 128 nested containers and refuses deeper text with a data
//! error, without recursing once per level of the refused text.

use gobby_core::json::Json;
use serde_json::error::Category;

const LIMIT: usize = 128;

/// `depth` nested arrays, or objects keyed `a`, around `null`, built without recursion.
fn nested(depth: usize, object: bool) -> String {
    let (open, close) = if object {
        (r#"{"a":"#, "}")
    } else {
        ("[", "]")
    };
    let mut text = open.repeat(depth);
    text.push_str("null");
    text.push_str(&close.repeat(depth));
    text
}

/// Container nesting of a parsed value, measured without recursion.
fn depth(value: &Json) -> usize {
    let mut deepest = 0;
    let mut pending = vec![(value, 0)];
    while let Some((value, level)) = pending.pop() {
        let children: Vec<&Json> = match value {
            Json::Array(items) => items.iter().collect(),
            Json::Object(entries) => entries.iter().map(|(_, item)| item).collect(),
            _ => continue,
        };
        deepest = deepest.max(level + 1);
        pending.extend(children.into_iter().map(|child| (child, level + 1)));
    }
    deepest
}

fn refused(text: &str) -> Category {
    Json::parse(text)
        .err()
        .unwrap_or_else(|| panic!("{} bytes of nesting parsed", text.len()))
        .classify()
}

#[test]
fn depth_at_limit_parses() {
    for object in [false, true] {
        let value = Json::parse(&nested(LIMIT, object)).expect("depth 128 parses");
        assert_eq!(depth(&value), LIMIT, "object: {object}");
    }
}

#[test]
fn depth_above_limit_is_a_data_error() {
    for object in [false, true] {
        assert_eq!(
            refused(&nested(LIMIT + 1, object)),
            Category::Data,
            "object: {object}"
        );
    }
}

#[test]
fn deep_text_is_refused_on_a_small_stack() {
    let category = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| refused(&nested(100_000, false)))
        .expect("spawn")
        .join()
        .expect("refusal does not panic");
    assert_eq!(category, Category::Data);
}

#[test]
fn brackets_inside_strings_do_not_count() {
    let text = format!(r#"["\"{}"]"#, "[{".repeat(200));
    let value = Json::parse(&text).expect("a string of brackets parses");
    assert_eq!(depth(&value), 1);
}

#[test]
fn closed_containers_release_their_depth() {
    let deep = nested(LIMIT - 1, false);
    let text = format!("[{deep},{deep}]");
    let value = Json::parse(&text).expect("siblings at the limit parse");
    assert_eq!(depth(&value), LIMIT);
}
