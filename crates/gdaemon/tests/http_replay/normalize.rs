//! Field normalizers of the corpus v3 closed set.
//!
//! The port of `tests/contracts/normalizers_v3.py`. A normalization unit is one document, one
//! side-effect entry's captures, or one db_delta table's images, and each unit has its own
//! `uuid_ordinal` counter. Every rule is an exact RFC 6901 pointer that must name a scalar leaf of
//! its unit: a pointer that matches nothing fails the unit, and no wildcard exists. `uuid_ordinal`
//! numbers UUIDs by first appearance in document order. `monotonic` masks integers and decimal text
//! (`-?[0-9]+`, as `pg_notify` payloads arrive) and is allowed only in a sequence unit (captures, or
//! a table ordered `as_recorded`); each sequence must strictly increase. `timestamp` masks RFC 3339
//! values inside the run window and fails any value outside it. `skill_reference_pointer` replaces
//! every skill reference path token inside a string by `@skill_reference@` and keeps the rest of
//! the string; a string without a token is unchanged and a non-string fails. `bytes` and `none`
//! leave the value unchanged. A document may also declare the collection rule `{"name": "unordered", "key":
//! <field>}` on the pointer of a list, which sorts that list by the JSON text of each item's key
//! field before the field rules and masks apply. The masks of a comparison run after the rules
//! (`http_corpus._comparison`).

use std::fmt;

use std::collections::BTreeMap;

use gobby_test_support::corpus_v2;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// One closed-set normalizer. `set` is a per-table ordering declaration, not a field normalizer,
/// so it is refused here (see `db_delta`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Normalizer {
    /// Every match of the regex inside a string value becomes `@pattern@`; the rest is kept.
    Pattern(String),
    Bytes,
    NoOp,
    UuidOrdinal,
    Monotonic,
    Timestamp,
    /// A timestamp inside the window, replaced by its dense rank in the unit (`@ts:<n>@`).
    TsRank,
    /// A number or decimal text, replaced by its dense rank in the unit (`@seq:<n>@`).
    SeqRank,
    /// A non-UUID string, numbered by first appearance in the unit (`@alias:<n>@`).
    Alias,
    /// A replay home prefix inside a string, replaced by `@run@`.
    RunHome,
    /// Every skill reference path token inside a string becomes `@skill_reference@`; the rest is
    /// kept (`skill_reference_pointer`).
    SkillReference,
    /// A string whose decimal seconds figures each become `@secs@`, keeping its words.
    SecondsText,
}

/// The token a `seconds_text` figure becomes (Python `SECONDS_TOKEN`).
const SECONDS_TOKEN: &str = "@secs@";
/// A decimal seconds figure standing alone as a word (Python `_SECONDS_FIGURE`).
const SECONDS_FIGURE: &str = r"(?<![0-9A-Za-z_.])[0-9]+\.[0-9]+s(?![0-9A-Za-z_])";

/// The run window that a `timestamp` value must lie within.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub start: OffsetDateTime,
    pub end: OffsetDateTime,
}

/// A normalization that fails the case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NormalizeError {
    /// The name is not in the closed set.
    UnknownName(String),
    /// `set` is declared per table, never per field.
    PerTableSet,
    /// A timestamp lies outside the run window.
    OutsideWindow { pointer: String },
    /// A monotonic sequence does not strictly increase at this pointer.
    NotMonotonic { pointer: String },
    /// A monotonic value is neither an integer nor decimal text at this pointer.
    NotInteger { pointer: String },
    /// A normalizer's pointer or column names no scalar leaf of its unit.
    NoMatch { pointer: String },
    /// A uuid_ordinal value is not a lowercase canonical UUID at this pointer.
    NotUuid { pointer: String },
    /// A timestamp value is not an RFC 3339 string with a UTC offset at this pointer.
    NotTimestamp { pointer: String },
    /// A timestamp's `after` names a column the item does not have.
    AfterMissing { pointer: String },
    /// A timestamp at this pointer is earlier than its `after` column.
    AfterViolated { pointer: String },
    /// A normalizer declaration is neither a closed-set name nor a `{name, after}` object that
    /// the position allows.
    BadSpec(String),
    /// A table's order is neither `set` nor `as_recorded`.
    BadOrder(String),
    /// `monotonic` is declared on a table ordered `set`.
    MonotonicNeedsSequence,
    /// `monotonic` is declared on a document or response value, which is not a sequence unit.
    MonotonicInDocument { pointer: String },
    /// A sequence unit's item is neither an object nor an array.
    NotAnObject { pointer: String },
    /// A seq_rank value is neither a number nor finite decimal text at this pointer.
    NotNumber { pointer: String },
    /// An alias value is not a string at this pointer.
    AliasNotString { pointer: String },
    /// An alias value is a UUID, which only uuid_ordinal may number.
    AliasUuid { pointer: String },
    /// A run_home value is not a string at this pointer.
    RunHomeNotString { pointer: String },
    /// A seconds_text value is not a string at this pointer.
    SecondsNotString { pointer: String },
    /// A seconds_text value holds no seconds figure and no `@secs@` token at this pointer.
    NoSecondsFigure { pointer: String },
    /// A side-effect entry's recorded value is not a list of captures.
    NotAList { pointer: String },
    /// A pattern value is not a string at this pointer.
    PatternNotString { pointer: String },
    /// A pattern's regex matches nothing inside the string at this pointer.
    PatternNoMatch { pointer: String },
    /// A pattern's regex does not compile, matches the empty string, or lacks a sample it matches
    /// in full.
    BadPattern { pattern: String, detail: String },
    /// A skill_reference_pointer value is not a string at this pointer.
    SkillReferenceNotString { pointer: String },
}

impl fmt::Display for NormalizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NormalizeError::UnknownName(name) => write!(f, "unknown normalizer {name:?}"),
            NormalizeError::PerTableSet => write!(f, "set is declared per table, not per field"),
            NormalizeError::OutsideWindow { pointer } => {
                write!(f, "timestamp at {pointer} lies outside the run window")
            }
            NormalizeError::NotMonotonic { pointer } => {
                write!(
                    f,
                    "monotonic sequence is not strictly increasing at {pointer}"
                )
            }
            NormalizeError::NotInteger { pointer } => {
                write!(f, "monotonic needs an integer at {pointer}")
            }
            NormalizeError::NoMatch { pointer } => {
                write!(f, "normalizer pointer {pointer} matches nothing")
            }
            NormalizeError::NotUuid { pointer } => {
                write!(f, "uuid_ordinal needs a canonical UUID at {pointer}")
            }
            NormalizeError::NotTimestamp { pointer } => {
                write!(
                    f,
                    "timestamp at {pointer} is not an ISO-8601 timestamp with a UTC offset"
                )
            }
            NormalizeError::AfterMissing { pointer } => {
                write!(f, "the after column of {pointer} does not exist")
            }
            NormalizeError::AfterViolated { pointer } => {
                write!(f, "{pointer} is earlier than its after column")
            }
            NormalizeError::BadSpec(spec) => write!(f, "bad normalizer declaration: {spec}"),
            NormalizeError::BadOrder(order) => {
                write!(f, "order {order:?} must be \"set\" or \"as_recorded\"")
            }
            NormalizeError::MonotonicNeedsSequence => {
                write!(f, "monotonic needs as_recorded order")
            }
            NormalizeError::MonotonicInDocument { pointer } => {
                write!(
                    f,
                    "monotonic needs a sequence unit, not the value at {pointer}"
                )
            }
            NormalizeError::NotAnObject { pointer } => write!(f, "{pointer} must be an object"),
            NormalizeError::NotNumber { pointer } => {
                write!(f, "seq_rank at {pointer}: the value is not a number")
            }
            NormalizeError::AliasNotString { pointer } => {
                write!(f, "alias needs a string at {pointer}")
            }
            NormalizeError::AliasUuid { pointer } => write!(f, "alias refuses a UUID at {pointer}"),
            NormalizeError::RunHomeNotString { pointer } => {
                write!(f, "run_home needs a string at {pointer}")
            }
            NormalizeError::SecondsNotString { pointer } => {
                write!(f, "seconds_text needs a string at {pointer}")
            }
            NormalizeError::NoSecondsFigure { pointer } => {
                write!(f, "seconds_text finds no seconds figure at {pointer}")
            }
            NormalizeError::NotAList { pointer } => write!(f, "{pointer} must be a list"),
            NormalizeError::PatternNotString { pointer } => {
                write!(f, "pattern needs a string at {pointer}")
            }
            NormalizeError::PatternNoMatch { pointer } => {
                write!(f, "pattern matches nothing in the string at {pointer}")
            }
            NormalizeError::BadPattern { pattern, detail } => {
                write!(f, "normalizer pattern {pattern:?} {detail}")
            }
            NormalizeError::SkillReferenceNotString { pointer } => {
                write!(f, "{SKILL_REFERENCE} needs a string at {pointer}")
            }
        }
    }
}

impl std::error::Error for NormalizeError {}

/// Map one normalizer name of the closed set to its normalizer.
pub fn parse_name(name: &str) -> Result<Normalizer, NormalizeError> {
    match name {
        "uuid_ordinal" => Ok(Normalizer::UuidOrdinal),
        "monotonic" => Ok(Normalizer::Monotonic),
        "timestamp" => Ok(Normalizer::Timestamp),
        "bytes" => Ok(Normalizer::Bytes),
        "none" => Ok(Normalizer::NoOp),
        "ts_rank" => Ok(Normalizer::TsRank),
        "seq_rank" => Ok(Normalizer::SeqRank),
        "alias" => Ok(Normalizer::Alias),
        "run_home" => Ok(Normalizer::RunHome),
        SKILL_REFERENCE => Ok(Normalizer::SkillReference),
        "seconds_text" => Ok(Normalizer::SecondsText),
        "set" => Err(NormalizeError::PerTableSet),
        other => Err(NormalizeError::UnknownName(other.to_owned())),
    }
}

/// Redact the `SECRET_KEYS` values of `document` at any depth (the v2 rule, unchanged).
pub fn redact(document: &Value) -> Value {
    let mut redacted = document.clone();
    corpus_v2::redact_secrets(&mut redacted);
    redacted
}

/// Normalize one document unit (Python `normalize_document`), then apply `mask` (RFC 6901
/// pointers replaced by `@mask@`). Every rule names a scalar leaf, the replacements are computed in
/// document order with one counter, and a monotonic rule is refused: only a sequence unit may
/// carry one. Redaction is the caller's step (Python redacts in `_normalize_response`).
pub fn normalize_document(
    document: &Value,
    mask: &Value,
    rules: &[(String, Normalizer)],
    window: &Window,
) -> Result<Value, NormalizeError> {
    let specs: Vec<(String, Spec)> = rules
        .iter()
        .map(|(pointer, normalizer)| {
            (
                pointer.clone(),
                Spec {
                    normalizer: normalizer.clone(),
                    after: None,
                },
            )
        })
        .collect();
    let mut out = document.clone();
    let mut ordinals = Ordinals::default();
    apply_rules(&mut out, &specs, &mut ordinals, false, window, "")?;
    ordinals.write_ranks(std::slice::from_mut(&mut out));
    corpus_v2::apply_masks(&mut out, mask);
    Ok(out)
}

/// The name of the collection rule `{"name": "unordered", "key": <field>}` (Python
/// `normalizers_v3.unordered_key`).
pub const UNORDERED: &str = "unordered";

/// The key field of an `unordered` collection rule, or `None` when `spec` is not one. A spec named
/// `unordered` must be exactly `{"name": "unordered", "key": <non-empty field>}`.
pub fn parse_unordered(spec: &Value) -> Option<Result<String, NormalizeError>> {
    let map = spec.as_object()?;
    if map.get("name").and_then(Value::as_str) != Some(UNORDERED) {
        return None;
    }
    let key = map
        .get("key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty() && map.len() == 2);
    Some(
        key.map(str::to_owned)
            .ok_or_else(|| NormalizeError::BadSpec(spec.to_string())),
    )
}

/// A document's declarations split into its collection rules (pointer and key field) and its
/// field rules, each keyed by RFC 6901 pointer.
pub type DocumentRules = (Vec<(String, String)>, Vec<(String, Normalizer)>);

/// Split a document's declarations (a case's `normalizers`) into collection and field rules.
pub fn document_rules<'a>(
    declared: impl IntoIterator<Item = (&'a String, &'a Value)>,
) -> Result<DocumentRules, NormalizeError> {
    let mut collections = Vec::new();
    let mut fields = Vec::new();
    for (pointer, spec) in declared {
        match parse_unordered(spec) {
            Some(key) => collections.push((pointer.clone(), key?)),
            None => fields.push((pointer.clone(), parse_spec(spec, false)?.normalizer)),
        }
    }
    Ok((collections, fields))
}

/// Sort each list a collection rule names by the JSON text of its items' key field (Python
/// `normalize_document`), outermost pointer first, so the field rules and the masks address the
/// sorted list and row order is never compared.
pub fn sort_collections(
    document: &mut Value,
    collections: &[(String, String)],
) -> Result<(), NormalizeError> {
    let mut ordered: Vec<&(String, String)> = collections.iter().collect();
    ordered.sort_by_key(|(pointer, _)| pointer.matches('/').count());
    for (pointer, key) in ordered {
        let items = document
            .pointer_mut(pointer)
            .ok_or_else(|| NormalizeError::NoMatch {
                pointer: pointer.clone(),
            })?
            .as_array_mut()
            .ok_or_else(|| NormalizeError::NotAList {
                pointer: pointer.clone(),
            })?;
        for (index, item) in items.iter().enumerate() {
            if item.get(key.as_str()).is_none() || !item.is_object() {
                return Err(NormalizeError::NoMatch {
                    pointer: format!("{pointer}/{index}/{}", escape_token(key)),
                });
            }
        }
        items.sort_by_key(|item| item[key.as_str()].to_string());
    }
    Ok(())
}

/// Normalize one sequence unit: each item is a document whose rules are pointers relative to the
/// item (Python `_normalize_items`). The counter is shared by the items, and every `monotonic`
/// pointer is checked across the items in order after all of them have validated.
pub fn normalize_items(
    items: &[Value],
    rules: &[(String, Spec)],
    sequence: bool,
    where_: &str,
    window: &Window,
) -> Result<Vec<Value>, NormalizeError> {
    let mut out = items.to_vec();
    let mut ordinals = Ordinals::default();
    let mut monotonic = Vec::new();
    for (index, item) in out.iter_mut().enumerate() {
        let prefix = format!("{where_}[{index}]");
        if !matches!(item, Value::Object(_) | Value::Array(_)) {
            return Err(NormalizeError::NotAnObject { pointer: prefix });
        }
        ordinals.item = index;
        monotonic = apply_rules(item, rules, &mut ordinals, sequence, window, &prefix)?;
    }
    check_monotonic(&mut out, &monotonic, where_)?;
    ordinals.write_ranks(&mut out);
    Ok(out)
}

/// Apply one unit's rules to `node` (Python `_apply_rules`). Every pointer must name a scalar leaf
/// of `node`; the checks run in Python's order (the pointer, then the value, then `after`), and the
/// replacements are written only after every rule has validated. Returns the monotonic pointers
/// for the caller's sequence check.
fn apply_rules(
    node: &mut Value,
    rules: &[(String, Spec)],
    ordinals: &mut Ordinals,
    sequence: bool,
    window: &Window,
    prefix: &str,
) -> Result<Vec<String>, NormalizeError> {
    let mut leaves = Vec::new();
    collect_leaves(node, "", &mut leaves);
    for (pointer, _) in rules {
        if !leaves.contains(pointer) {
            return Err(NormalizeError::NoMatch {
                pointer: format!("{prefix}{pointer}"),
            });
        }
    }
    let mut ordered: Vec<&(String, Spec)> = rules.iter().collect();
    ordered.sort_by_key(|(pointer, _)| leaves.iter().position(|leaf| leaf == pointer));

    let mut monotonic = Vec::new();
    let mut writes: Vec<(String, Value)> = Vec::new();
    for (pointer, spec) in ordered {
        let where_ = format!("{prefix}{pointer}");
        let value = node
            .pointer(pointer)
            .ok_or_else(|| NormalizeError::NoMatch {
                pointer: where_.clone(),
            })?;
        match &spec.normalizer {
            Normalizer::Bytes | Normalizer::NoOp => {}
            Normalizer::Pattern(pattern) => {
                let Value::String(text) = value else {
                    return Err(NormalizeError::PatternNotString { pointer: where_ });
                };
                let replaced = replace_pattern(pattern, text, PATTERN_TOKEN)?
                    .ok_or(NormalizeError::PatternNoMatch { pointer: where_ })?;
                writes.push((pointer.clone(), json!(replaced)));
            }
            Normalizer::RunHome => {
                let Value::String(text) = value else {
                    return Err(NormalizeError::RunHomeNotString { pointer: where_ });
                };
                if let Some(replaced) = replace_pattern(RUN_HOME_PATTERN, text, "@run@")? {
                    writes.push((pointer.clone(), json!(replaced)));
                }
            }
            Normalizer::Monotonic => {
                if !sequence {
                    return Err(NormalizeError::MonotonicInDocument { pointer: where_ });
                }
                monotonic.push(pointer.clone());
            }
            Normalizer::UuidOrdinal => match value {
                Value::String(text) if is_uuid(text) => {
                    let number = ordinals.number(text);
                    writes.push((pointer.clone(), json!(format!("@uuid:{number}@"))));
                }
                _ => return Err(NormalizeError::NotUuid { pointer: where_ }),
            },
            Normalizer::SeqRank => {
                let key = decimal_key(value).ok_or_else(|| NormalizeError::NotNumber {
                    pointer: where_.clone(),
                })?;
                ordinals.seq.push((ordinals.item, pointer.clone(), key));
            }
            Normalizer::Alias => match value {
                Value::String(text) if is_uuid(&text.to_lowercase()) => {
                    return Err(NormalizeError::AliasUuid { pointer: where_ });
                }
                Value::String(text) => {
                    let number = ordinals.alias(text);
                    writes.push((pointer.clone(), json!(format!("@alias:{number}@"))));
                }
                _ => return Err(NormalizeError::AliasNotString { pointer: where_ }),
            },
            Normalizer::SkillReference => {
                let Value::String(text) = value else {
                    return Err(NormalizeError::SkillReferenceNotString { pointer: where_ });
                };
                writes.push((pointer.clone(), json!(replace_skill_references(text))));
            }
            Normalizer::SecondsText => {
                let Value::String(text) = value else {
                    return Err(NormalizeError::SecondsNotString { pointer: where_ });
                };
                let figure =
                    fancy_regex::Regex::new(SECONDS_FIGURE).expect("the seconds figure compiles");
                let found = figure.is_match(text).unwrap_or(false);
                if !found && !text.contains(SECONDS_TOKEN) {
                    return Err(NormalizeError::NoSecondsFigure { pointer: where_ });
                }
                let replaced = figure.replace_all(text, SECONDS_TOKEN).into_owned();
                writes.push((pointer.clone(), json!(replaced)));
            }
            Normalizer::Timestamp | Normalizer::TsRank => {
                let parsed = timestamp_at(value, &where_, window)?;
                if let Some(after) = &spec.after {
                    let sibling =
                        node.get(after.as_str())
                            .ok_or_else(|| NormalizeError::AfterMissing {
                                pointer: where_.clone(),
                            })?;
                    let earlier = timestamp_at(sibling, &format!("{prefix}/{after}"), window)?;
                    if parsed < earlier {
                        return Err(NormalizeError::AfterViolated { pointer: where_ });
                    }
                }
                if spec.normalizer == Normalizer::TsRank {
                    ordinals.ts.push((ordinals.item, pointer.clone(), parsed));
                } else {
                    writes.push((pointer.clone(), json!("@ts@")));
                }
            }
        }
    }
    for (pointer, value) in writes {
        if let Some(slot) = node.pointer_mut(&pointer) {
            *slot = value;
        }
    }
    Ok(monotonic)
}

/// Assert each `monotonic` pointer strictly increases across the items, then mask it (Python
/// `_check_monotonic`). The pointer in an error names the item, as `rows[1]/seq` does.
fn check_monotonic(
    items: &mut [Value],
    pointers: &[String],
    where_: &str,
) -> Result<(), NormalizeError> {
    for pointer in pointers {
        let mut previous: Option<i128> = None;
        for (index, item) in items.iter_mut().enumerate() {
            let where_pointer = format!("{where_}[{index}]{pointer}");
            let current = item
                .pointer(pointer)
                .ok_or_else(|| NormalizeError::NoMatch {
                    pointer: where_pointer.clone(),
                })?;
            let value = sequence_value(current).ok_or_else(|| NormalizeError::NotInteger {
                pointer: where_pointer.clone(),
            })?;
            if previous.is_some_and(|last| value <= last) {
                return Err(NormalizeError::NotMonotonic {
                    pointer: where_pointer,
                });
            }
            previous = Some(value);
            if let Some(slot) = item.pointer_mut(pointer) {
                *slot = json!("@seq@");
            }
        }
    }
    Ok(())
}

/// The integer a `monotonic` leaf holds: a JSON integer or decimal text (`-?[0-9]+`).
fn sequence_value(value: &Value) -> Option<i128> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from)),
        Value::String(text) => {
            let digits = text.strip_prefix('-').unwrap_or(text);
            let plain = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
            if plain {
                text.parse::<i128>().ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Escape one object key or array index as an RFC 6901 reference token (`_escape`).
pub fn escape_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// Every scalar leaf of `value` as an RFC 6901 pointer, in document order (`_leaf_pointers`).
/// Empty objects and arrays have no leaves, so a rule on them matches nothing.
fn collect_leaves(value: &Value, pointer: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                collect_leaves(child, &format!("{pointer}/{}", escape_token(key)), out);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                collect_leaves(child, &format!("{pointer}/{index}"), out);
            }
        }
        _ => out.push(pointer.to_owned()),
    }
}

/// A canonical UUID in lowercase only (`_UUID`).
fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                matches!(byte, b'0'..=b'9' | b'a'..=b'f')
            }
        })
}

/// First-appearance numbering of UUIDs and aliases within one normalization unit, and the values
/// its rank rules collect: (item index, pointer, ordering key), written once the unit validates.
#[derive(Default)]
struct Ordinals {
    uuids: BTreeMap<String, usize>,
    aliases: BTreeMap<String, usize>,
    item: usize,
    ts: Vec<(usize, String, OffsetDateTime)>,
    seq: Vec<(usize, String, DecimalKey)>,
}

impl Ordinals {
    fn number(&mut self, text: &str) -> usize {
        let next = self.uuids.len() + 1;
        *self.uuids.entry(text.to_owned()).or_insert(next)
    }

    fn alias(&mut self, text: &str) -> usize {
        let next = self.aliases.len() + 1;
        *self.aliases.entry(text.to_owned()).or_insert(next)
    }

    /// Replace every ranked value of the unit by its dense rank (Python `write_ranks`).
    fn write_ranks(&mut self, nodes: &mut [Value]) {
        fn write<K: Ord + Clone>(nodes: &mut [Value], entries: &[(usize, String, K)], tag: &str) {
            let mut keys: Vec<K> = entries.iter().map(|(_, _, key)| key.clone()).collect();
            keys.sort();
            keys.dedup();
            for (item, pointer, key) in entries {
                let rank = keys.binary_search(key).map_or(0, |index| index + 1);
                if let Some(slot) = nodes
                    .get_mut(*item)
                    .and_then(|node| node.pointer_mut(pointer))
                {
                    *slot = json!(format!("@{tag}:{rank}@"));
                }
            }
        }
        write(nodes, &self.ts, "ts");
        write(nodes, &self.seq, "seq");
        self.ts.clear();
        self.seq.clear();
    }
}

/// A finite decimal as an exactly ordered key: sign, integer digits and fraction digits, with
/// leading and trailing zeros stripped (Python orders `Decimal` values).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DecimalKey {
    negative: bool,
    integer: String,
    fraction: String,
}

impl Ord for DecimalKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let magnitude =
            |key: &DecimalKey| (key.integer.len(), key.integer.clone(), key.fraction.clone());
        match (self.negative, other.negative) {
            (false, true) => std::cmp::Ordering::Greater,
            (true, false) => std::cmp::Ordering::Less,
            (false, false) => magnitude(self).cmp(&magnitude(other)),
            (true, true) => magnitude(other).cmp(&magnitude(self)),
        }
    }
}

impl PartialOrd for DecimalKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The ordering key of a seq_rank value: a JSON number or decimal text (`-?digits[.digits]`).
fn decimal_key(value: &Value) -> Option<DecimalKey> {
    let text = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.trim().to_owned(),
        _ => return None,
    };
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(&text)),
    };
    let (integer, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if (integer.is_empty() && fraction.is_empty()) || !digits(integer) || !digits(fraction) {
        return None;
    }
    let integer = integer.trim_start_matches('0').to_owned();
    let fraction = fraction.trim_end_matches('0').to_owned();
    let zero = integer.is_empty() && fraction.is_empty();
    Some(DecimalKey {
        negative: negative && !zero,
        integer,
        fraction,
    })
}

/// A field normalizer with its optional `after` sibling (`_spec` of `normalizers_v3.py`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub normalizer: Normalizer,
    /// The sibling column a `timestamp` may not precede. Only db_delta columns may declare it.
    pub after: Option<String>,
}

/// The order a db_delta table declares. `Set` rows are sorted by key before ordinals run;
/// `AsRecorded` rows are a sequence, which `monotonic` requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Set,
    AsRecorded,
}

/// Parse a table's declared order.
pub fn parse_order(text: &str) -> Result<Order, NormalizeError> {
    match text {
        "set" => Ok(Order::Set),
        "as_recorded" => Ok(Order::AsRecorded),
        other => Err(NormalizeError::BadOrder(other.to_owned())),
    }
}

/// Parse one normalizer declaration: a closed-set name, or `{"name": ..., "after": ...}` for a
/// timestamp. `allow_after` is true for db_delta columns and false for documents and captures.
pub fn parse_spec(spec: &Value, allow_after: bool) -> Result<Spec, NormalizeError> {
    let refused = || NormalizeError::BadSpec(spec.to_string());
    if let Some(pattern) = parse_pattern(spec) {
        return Ok(Spec {
            normalizer: Normalizer::Pattern(pattern?),
            after: None,
        });
    }
    let (name, after) = match spec {
        Value::String(name) => (name.as_str(), None),
        Value::Object(map) if map.keys().all(|key| key == "name" || key == "after") => {
            let name = map
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(refused)?;
            let after = match map.get("after") {
                None | Some(Value::Null) => None,
                Some(Value::String(column)) => Some(column.clone()),
                Some(_) => return Err(refused()),
            };
            (name, after)
        }
        _ => return Err(refused()),
    };
    let normalizer = parse_name(name).map_err(|_| refused())?;
    let takes_after = matches!(normalizer, Normalizer::Timestamp | Normalizer::TsRank);
    if after.is_some() && (!allow_after || !takes_after) {
        return Err(refused());
    }
    Ok(Spec { normalizer, after })
}

/// The name of the in-string rule `{"name": "pattern", "pattern": <regex>, "sample": <text>}`
/// (Python `normalizers_v3.PATTERN`), and the token each match becomes.
pub const PATTERN: &str = "pattern";
pub const PATTERN_TOKEN: &str = "@pattern@";

// Both replay harnesses give their isolated homes a distinct path component.
const RUN_HOME_PATTERN: &str = concat!(
    r#"(?<![^\s="'`<>()\[\]{},;:|])/(?:[^/\s="'`<>()\[\]{},;:|]+/)*?"#,
    r"(?:\.gobby-home|gobby-full-daemon-[A-Za-z0-9]+/home)",
    r#"(?=$|[/\s="'`<>()\[\]{},;:|])"#,
);

/// The texts a pattern is searched in, from every offset, for an empty match. The sample is
/// searched alone and inside surrounding text as well (Python `normalizers_v3.ZERO_WIDTH_PROBES`).
const ZERO_WIDTH_PROBES: [&str; 7] = ["", " ", "a", "0", "_", "-", "a b-c_0.1:/\n"];

/// The regex of a `pattern` rule, or `None` when `spec` is not one. A spec named `pattern` must be
/// exactly `{"name": "pattern", "pattern": <regex>, "sample": <text>}`. Its regex must compile,
/// must match its sample in full, and must not match the empty string at any offset of the
/// zero-width probes (Python `normalizers_v3.pattern_of`).
pub fn parse_pattern(spec: &Value) -> Option<Result<String, NormalizeError>> {
    let map = spec.as_object()?;
    if map.get("name").and_then(Value::as_str) != Some(PATTERN) {
        return None;
    }
    let Some(pattern) = map
        .get("pattern")
        .and_then(Value::as_str)
        .filter(|pattern| {
            !pattern.is_empty()
                && map
                    .keys()
                    .all(|key| matches!(key.as_str(), "name" | "pattern" | "sample"))
        })
    else {
        return Some(Err(NormalizeError::BadSpec(spec.to_string())));
    };
    let bad = |detail: String| NormalizeError::BadPattern {
        pattern: pattern.to_owned(),
        detail,
    };
    let Some(sample) = map.get("sample").and_then(Value::as_str) else {
        return Some(Err(bad(
            "needs a sample string that it matches in full".to_owned()
        )));
    };
    Some(check_pattern(pattern, sample).map(|()| pattern.to_owned()))
}

/// The checks of a declared pattern beyond its shape: it compiles, it finds no empty match from
/// any offset of a probe, and it matches `sample` in full.
fn check_pattern(pattern: &str, sample: &str) -> Result<(), NormalizeError> {
    let bad = |detail: String| NormalizeError::BadPattern {
        pattern: pattern.to_owned(),
        detail,
    };
    let compiled = compile_pattern(pattern)?;
    let framed = [format!(" {sample} "), format!("a{sample}a")];
    let probes = ZERO_WIDTH_PROBES
        .into_iter()
        .chain([sample])
        .chain(framed.iter().map(String::as_str));
    for probe in probes {
        let offsets = probe
            .char_indices()
            .map(|(offset, _)| offset)
            .chain([probe.len()]);
        for offset in offsets {
            let found = compiled
                .find_from_pos(probe, offset)
                .map_err(|_| bad("failed while matching".to_owned()))?;
            if found.is_some_and(|found| found.start() == found.end()) {
                return Err(bad("matches the empty string".to_owned()));
            }
        }
    }
    let whole = fancy_regex::Regex::new(&format!(r"\A(?:{pattern})\z"))
        .map_err(|_| bad("does not compile".to_owned()))?;
    if !whole
        .is_match(sample)
        .map_err(|_| bad("failed while matching".to_owned()))?
    {
        return Err(bad(format!("does not match its sample {sample:?} in full")));
    }
    Ok(())
}

fn compile_pattern(pattern: &str) -> Result<fancy_regex::Regex, NormalizeError> {
    let bad = |detail: &str| NormalizeError::BadPattern {
        pattern: pattern.to_owned(),
        detail: detail.to_owned(),
    };
    let compiled = fancy_regex::Regex::new(pattern).map_err(|_| bad("does not compile"))?;
    let whole = fancy_regex::Regex::new(&format!("^(?:{pattern})$"))
        .map_err(|_| bad("does not compile"))?;
    if whole.is_match("").map_err(|_| bad("does not compile"))? {
        return Err(bad("matches the empty string"));
    }
    Ok(compiled)
}

/// `text` with every match of `pattern` replaced by the fixed token, or `None` when nothing matched.
fn replace_pattern(
    pattern: &str,
    text: &str,
    replacement: &str,
) -> Result<Option<String>, NormalizeError> {
    let compiled = compile_pattern(pattern)?;
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut matched = false;
    for found in compiled.find_iter(text) {
        let found = found.map_err(|_| NormalizeError::BadPattern {
            pattern: pattern.to_owned(),
            detail: "failed while matching".to_owned(),
        })?;
        out.push_str(&text[last..found.start()]);
        out.push_str(replacement);
        last = found.end();
        matched = true;
    }
    out.push_str(&text[last..]);
    Ok(matched.then_some(out))
}

/// The named in-string normalizer (Python `normalizers_v3.SKILL_REFERENCE`) and the placeholder
/// each skill reference path token becomes.
pub const SKILL_REFERENCE: &str = "skill_reference_pointer";
pub const SKILL_REFERENCE_TOKEN: &str = "@skill_reference@";

/// One skill reference path token, the same text as Python `SKILL_REFERENCE_REGEX`: a lowercase
/// skill name not glued to a word character or hyphen on its left, `:references/`, one or more
/// non-empty segments without dots joined by single slashes, and `.md` not followed by a word
/// character. Every class is spelled in ASCII so both engines read it alike.
const SKILL_REFERENCE_REGEX: &str = concat!(
    r"(?<![A-Za-z0-9_-])[a-z0-9-]+:references/",
    r"(?:[A-Za-z0-9_-]+/)*[A-Za-z0-9_-]+\.md(?![A-Za-z0-9_])"
);

/// `text` with every skill reference path token replaced by the placeholder; a text without one
/// comes back unchanged.
fn replace_skill_references(text: &str) -> String {
    static COMPILED: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(|| {
        fancy_regex::Regex::new(SKILL_REFERENCE_REGEX).expect("the skill reference regex compiles")
    });
    COMPILED
        .replace_all(text, fancy_regex::NoExpand(SKILL_REFERENCE_TOKEN))
        .into_owned()
}

/// Normalize one db_delta table's images (Python `normalize_images`): one unit, in the order
/// given. A column is the rule on the pointer `/<column>`, as Python builds it. Only `as_recorded`
/// allows `monotonic`, and its values run across the images in that order.
pub fn normalize_images(
    images: &[Value],
    rules: &[(String, Spec)],
    order: Order,
    window: &Window,
) -> Result<Vec<Value>, NormalizeError> {
    if order == Order::Set
        && rules
            .iter()
            .any(|(_, spec)| spec.normalizer == Normalizer::Monotonic)
    {
        return Err(NormalizeError::MonotonicNeedsSequence);
    }
    let pointed: Vec<(String, Spec)> = rules
        .iter()
        .map(|(column, spec)| (format!("/{column}"), spec.clone()))
        .collect();
    normalize_items(images, &pointed, order == Order::AsRecorded, "rows", window)
}

/// Read a timestamp: an RFC 3339 string with a UTC offset, inside the run window.
fn timestamp_at(
    value: &Value,
    pointer: &str,
    window: &Window,
) -> Result<OffsetDateTime, NormalizeError> {
    let parsed = match value {
        Value::String(text) => OffsetDateTime::parse(text, &Rfc3339).ok(),
        _ => None,
    };
    let parsed = parsed.ok_or_else(|| NormalizeError::NotTimestamp {
        pointer: pointer.to_owned(),
    })?;
    if parsed < window.start || parsed > window.end {
        return Err(NormalizeError::OutsideWindow {
            pointer: pointer.to_owned(),
        });
    }
    Ok(parsed)
}

/// Replay one normalizer vector (`tests/contracts/normalizer_vectors.json`) through the same
/// functions the comparison uses.
pub fn run_vector(vector: &Value, window: &Window) -> Result<Value, NormalizeError> {
    let kind = vector["kind"].as_str().unwrap_or_default();
    let declared = vector["normalizers"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    match kind {
        "rows" => {
            let order = parse_order(vector["order"].as_str().unwrap_or_default())?;
            let key: Vec<&str> = vector["key"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let mut rows = vector["rows"].as_array().cloned().unwrap_or_default();
            if order == Order::Set {
                rows.sort_by_key(|row| {
                    key.iter()
                        .map(|column| row[*column].to_string())
                        .collect::<Vec<String>>()
                });
            }
            let rules = column_rules(&declared)?;
            Ok(Value::Array(normalize_images(
                &rows, &rules, order, window,
            )?))
        }
        "captures" => {
            let items = vector["items"].as_array().cloned().unwrap_or_default();
            let rules = pointer_specs(&declared)?;
            Ok(Value::Array(normalize_items(
                &items, &rules, true, "captures", window,
            )?))
        }
        "document" => {
            let (collections, rules) = document_rules(&declared)?;
            let mut document = vector["document"].clone();
            sort_collections(&mut document, &collections)?;
            let mask = vector.get("mask").cloned().unwrap_or_else(|| json!([]));
            normalize_document(&document, &mask, &rules, window)
        }
        other => Err(NormalizeError::UnknownName(other.to_owned())),
    }
}

/// A db_delta table's column declarations, which may declare `after`.
fn column_rules(
    declared: &serde_json::Map<String, Value>,
) -> Result<Vec<(String, Spec)>, NormalizeError> {
    declared
        .iter()
        .map(|(column, spec)| Ok((column.clone(), parse_spec(spec, true)?)))
        .collect()
}

/// A document's or capture item's pointer declarations, keyed by RFC 6901 pointer.
fn pointer_specs(
    declared: &serde_json::Map<String, Value>,
) -> Result<Vec<(String, Spec)>, NormalizeError> {
    declared
        .iter()
        .map(|(pointer, spec)| Ok((pointer.clone(), parse_spec(spec, false)?)))
        .collect()
}

#[cfg(test)]
#[path = "normalize_tests.rs"]
mod tests;

/// The normalizer vector file replayed through [`run_vector`].
#[cfg(test)]
mod vector_tests {
    use super::{Window, run_vector};
    use serde_json::Value;
    use std::path::PathBuf;
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;

    #[test]
    fn normalizer_vectors_replay_through_normalize_rs() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/contracts/normalizer_vectors.json");
        let file: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read vectors")).expect("json");
        let at = |key: &str| {
            OffsetDateTime::parse(
                file["window"][key].as_str().expect("window bound"),
                &Rfc3339,
            )
            .expect("window bound is RFC 3339")
        };
        let window = Window {
            start: at("start"),
            end: at("end"),
        };
        let vectors = file["vectors"].as_array().expect("vectors");
        assert_eq!(vectors.len(), 24, "the vector file has 24 vectors");
        for vector in vectors {
            let id = vector["id"].as_str().unwrap_or("vector");
            let result = run_vector(vector, &window);
            match vector["expect"].as_str() {
                Some("pass") => {
                    let normalized = result.unwrap_or_else(|error| panic!("{id}: {error}"));
                    assert_eq!(normalized, vector["normalized"], "{id}");
                }
                Some("fail") => {
                    let error = result.expect_err(&format!("{id} must fail"));
                    let expected = vector["error"]
                        .as_str()
                        .expect("fail vectors name an error");
                    let text = error.to_string();
                    assert!(text.contains(expected), "{id}: {text:?} lacks {expected:?}");
                }
                other => panic!("{id}: unknown expect {other:?}"),
            }
        }
    }
}
