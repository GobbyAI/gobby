use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

use fancy_regex::Regex;
use serde::de::IgnoredAny;
use serde_yaml::Value;
use tree_sitter::{Node, Parser, TreeCursor};

use super::{MAX_SKILL_MD_BYTES, MAX_YAML_ALIASES, ParseError};

const MAX_TREE_DEPTH: usize = 256;
const MAX_VALUE_DEPTH: usize = 128;

static INTEGER: LazyLock<Result<Regex, fancy_regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"\A[-+]?(?:0b[01_]+|0[0-7_]+|0|[1-9][0-9_]*|0x[0-9a-fA-F_]+|[1-9][0-9_]*(?::[0-5]?[0-9])+)\z",
    )
});
static FLOAT: LazyLock<Result<Regex, fancy_regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"\A(?:[-+]?[0-9][0-9_]*\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))\z",
    )
});

fn syntax_tree(input: &str) -> Result<tree_sitter::Tree, ParseError> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_yaml::LANGUAGE.into())
        .map_err(invalid)?;
    let tree = parser
        .parse(input, None)
        .ok_or_else(|| invalid("YAML parser unavailable"))?;
    if tree.root_node().has_error() {
        // Ask yaml_serde for its diagnostic without following aliases or
        // deserializing values from a syntactically invalid tree.
        let error = serde_yaml::from_str::<IgnoredAny>(input).err().map_or_else(
            || "unexpected YAML syntax".to_owned(),
            |error| error.to_string(),
        );
        return Err(invalid(error));
    }

    Ok(tree)
}

pub(crate) fn export_frontmatter(value: &impl serde::Serialize) -> Result<String, ParseError> {
    let yaml = serde_yaml::to_string(value).map_err(invalid)?;
    let tree = syntax_tree(&yaml)?;
    let mut cursor = tree.walk();
    let mut output = String::with_capacity(yaml.len());
    let mut offset = 0;
    loop {
        let node = cursor.node();
        if node.kind() == "plain_scalar" {
            let span = node.byte_range();
            let raw = &yaml[span.clone()];
            if let Some(replacement) = export_scalar(raw) {
                output.push_str(&yaml[offset..span.start]);
                output.push_str(&replacement);
                offset = span.end;
            }
        }
        if !advance(&mut cursor) {
            break;
        }
    }
    output.push_str(&yaml[offset..]);
    Ok(output)
}

// The serializer resolves YAML 1.2 scalars. Exports also need to preserve their
// types when loaded by the YAML 1.1 reader used by Python.
fn export_scalar(raw: &str) -> Option<String> {
    let normalized = normalize(raw);
    if raw == "<<" || date_like(raw) || !matches!(normalized, Ok(None)) {
        match serde_yaml::from_str::<Value>(raw).ok()? {
            Value::String(_) => return Some(format!("'{}'", raw.replace('\'', "''"))),
            Value::Number(_) if normalized.ok().flatten()?.starts_with('"') => {
                let (mantissa, exponent) = raw.split_once(['e', 'E'])?;
                let decimal = if mantissa.contains('.') { "" } else { ".0" };
                let sign = if exponent.starts_with(['+', '-']) {
                    ""
                } else {
                    "+"
                };
                return Some(format!("{mantissa}{decimal}e{sign}{exponent}"));
            }
            _ => {}
        }
    }
    None
}

fn date_like(raw: &str) -> bool {
    raw.as_bytes().get(..10).is_some_and(|prefix| {
        prefix.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        })
    })
}

pub(super) fn load(input: &str) -> Result<Value, ParseError> {
    let tree = syntax_tree(input)?;
    let mut cursor = tree.walk();
    let mut aliases = 0;
    loop {
        if cursor.node().kind() == "alias" {
            aliases += 1;
            if aliases > MAX_YAML_ALIASES {
                return Err(ParseError::Aliases);
            }
        }
        if !advance(&mut cursor) {
            break;
        }
    }

    let mut bounds = Bounds::default();
    bounds.measure(tree.root_node(), input, 0)?;
    let mut normalized = String::with_capacity(input.len());
    let mut offset = 0;
    for (span, replacement) in bounds.replacements {
        normalized.push_str(&input[offset..span.start]);
        normalized.push_str(&replacement);
        offset = span.end;
    }
    normalized.push_str(&input[offset..]);

    let mut value: Value = serde_yaml::from_str(&normalized).map_err(invalid)?;
    value.apply_merge().map_err(invalid)?;
    Ok(value)
}

#[derive(Default)]
struct Bounds<'a> {
    anchors: HashMap<&'a str, Cost>,
    replacements: Vec<(Range<usize>, String)>,
}

#[derive(Clone, Copy)]
struct Cost {
    bytes: usize,
    depth: usize,
}

impl<'a> Bounds<'a> {
    fn measure(
        &mut self,
        node: Node<'_>,
        source: &'a str,
        depth: usize,
    ) -> Result<Cost, ParseError> {
        if depth > MAX_TREE_DEPTH {
            return Err(invalid("YAML nesting limit exceeded"));
        }
        if node.kind() == "alias" {
            let name = &source[node.start_byte() + 1..node.end_byte()];
            return self
                .anchors
                .get(name)
                .copied()
                .ok_or_else(|| invalid("undefined or recursive YAML alias"));
        }
        if node.kind() == "plain_scalar" {
            let explicitly_tagged = node.prev_named_sibling().is_some_and(|sibling| {
                sibling.kind() == "tag"
                    || sibling.kind() == "anchor"
                        && sibling
                            .prev_named_sibling()
                            .is_some_and(|previous| previous.kind() == "tag")
            });
            let raw = &source[node.byte_range()];
            let replacement = if explicitly_tagged {
                None
            } else {
                normalize(raw)?
            };
            let bytes = replacement.as_ref().map_or(raw.len(), String::len) + 1;
            if let Some(replacement) = replacement {
                self.replacements.push((node.byte_range(), replacement));
            }
            return Ok(Cost { bytes, depth: 0 });
        }
        if node.kind() == "tag" {
            let tag = &source[node.byte_range()];
            if !matches!(
                tag,
                "!" | "!!str" | "!!int" | "!!float" | "!!bool" | "!!null" | "!!map" | "!!seq"
            ) {
                return Err(invalid("unsupported YAML tag"));
            }
        }

        let mut cost = Cost {
            bytes: if node.named_child_count() == 0 {
                node.byte_range().len() + 1
            } else {
                1
            },
            depth: 0,
        };
        let mut cursor = node.walk();
        let mut anchor = None;
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "comment" => continue,
                "anchor" => anchor = Some(&source[child.start_byte() + 1..child.end_byte()]),
                _ => {
                    let child = self.measure(child, source, depth + 1)?;
                    cost.bytes = cost.bytes.saturating_add(child.bytes);
                    cost.depth = cost.depth.max(child.depth);
                }
            }
        }
        if matches!(
            node.kind(),
            "flow_sequence" | "block_sequence" | "flow_mapping" | "block_mapping"
        ) {
            cost.depth += 1;
        }
        if cost.bytes > MAX_SKILL_MD_BYTES || cost.depth > MAX_VALUE_DEPTH {
            return Err(invalid("expanded YAML exceeds resource limits"));
        }
        if let Some(name) = anchor
            && self.anchors.insert(name, cost).is_some()
        {
            return Err(invalid("duplicate YAML anchor"));
        }
        Ok(cost)
    }
}

fn advance(cursor: &mut TreeCursor<'_>) -> bool {
    if cursor.goto_first_child() {
        return true;
    }
    while !cursor.goto_next_sibling() {
        if !cursor.goto_parent() {
            return false;
        }
    }
    true
}

fn normalize(raw: &str) -> Result<Option<String>, ParseError> {
    let boolean = match raw {
        "yes" | "Yes" | "YES" | "on" | "On" | "ON" => Some("true"),
        "no" | "No" | "NO" | "off" | "Off" | "OFF" => Some("false"),
        _ => None,
    };
    if let Some(boolean) = boolean {
        return Ok(Some(boolean.to_owned()));
    }
    if !raw.starts_with(|ch: char| ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.'))
        || raw.contains(char::is_whitespace)
    {
        return Ok(None);
    }

    if matches(&INTEGER, raw)? {
        let plain = raw.replace('_', "");
        let negative = plain.starts_with('-');
        let digits = plain.trim_start_matches(['+', '-']);
        let number = if digits.contains(':') {
            digits.split(':').try_fold(0_u64, |total, part| {
                total.checked_mul(60)?.checked_add(part.parse().ok()?)
            })
        } else {
            let (radix, digits) = if let Some(digits) = digits.strip_prefix("0b") {
                (2, digits)
            } else if let Some(digits) = digits.strip_prefix("0x") {
                (16, digits)
            } else if digits.starts_with('0') {
                (8, digits)
            } else {
                (10, digits)
            };
            u64::from_str_radix(digits, radix).ok()
        };
        let number = number.ok_or_else(|| invalid("YAML integer is out of range"))?;
        let sign = if negative { "-" } else { "" };
        return Ok(Some(format!("{sign}{number}")));
    }
    if matches(&FLOAT, raw)? {
        let plain = raw.replace('_', "");
        if plain.contains(':') {
            let sign = if plain.starts_with('-') { -1.0 } else { 1.0 };
            let value = plain
                .trim_start_matches(['+', '-'])
                .split(':')
                .try_fold(0.0, |total, part| {
                    part.parse::<f64>().map(|part| total * 60.0 + part)
                })
                .map_err(invalid)?;
            return Ok(Some(format!("{:e}", sign * value)));
        }
        return Ok((plain != raw).then_some(plain));
    }
    // Some plain scalars, such as 0o10 and 1e3, resolve as numbers only
    // under the YAML 1.2 rules used by yaml_serde.
    if serde_yaml::from_str::<Value>(raw).is_ok_and(|value| value.is_number()) {
        return serde_json::to_string(raw).map(Some).map_err(invalid);
    }
    Ok(None)
}

fn matches(pattern: &Result<Regex, fancy_regex::Error>, scalar: &str) -> Result<bool, ParseError> {
    pattern
        .as_ref()
        .map_err(invalid)?
        .is_match(scalar)
        .map_err(invalid)
}

fn invalid(error: impl std::fmt::Display) -> ParseError {
    ParseError::Frontmatter(format!("Invalid YAML in frontmatter: {error}"))
}
