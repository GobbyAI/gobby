//! pydantic-core 2.41.5's strict JSON validation over carrier nodes, returning what
//! `dump_python(mode="json")` would store.

use std::cmp::Ordering;
use std::collections::HashMap;

use super::messages::{self, ErrorKind, LineError, Loc};
use super::schema::{Bounds, Extra, Field, Node, Schema};
use crate::json::Json;

type Outcome = Result<Json, Vec<LineError>>;

fn fail(kind: ErrorKind) -> Outcome {
    Err(vec![LineError::new(kind)])
}

/// How exactly a value matched its schema; smart unions keep the best.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Exactness {
    Lax,
    Strict,
    Exact,
}

/// pydantic-core's validation state for smart unions.
#[derive(Debug, Default)]
struct State {
    exactness: Option<Exactness>,
    fields_set: Option<usize>,
}

impl State {
    fn floor(&mut self, exactness: Exactness) {
        if let Some(current) = self.exactness {
            self.exactness = Some(current.min(exactness));
        }
    }
}

/// Validates `input` against `schema` as `TypeAdapter.validate_json(..., strict=True)`
/// followed by `dump_python(mode="json")`.
pub(crate) fn validate(schema: &Schema, input: &Json) -> Result<Json, Vec<LineError>> {
    Interpreter { refs: &schema.refs }.node(&schema.root, input, &mut State::default())
}

struct Interpreter<'a> {
    refs: &'a HashMap<String, Node>,
}

impl Interpreter<'_> {
    fn node(&self, node: &Node, input: &Json, state: &mut State) -> Outcome {
        match node {
            Node::Any => Ok(input.clone()),
            Node::Bool => match input {
                Json::Bool(_) => Ok(input.clone()),
                _ => fail(ErrorKind::BoolType),
            },
            Node::Int(bounds) => match input {
                Json::Int(_) => check_bounds(bounds, input),
                _ => fail(ErrorKind::IntType),
            },
            Node::Float(bounds) => {
                let value = match input {
                    Json::Float(number) => Json::Float(*number),
                    Json::Int(digits) => match digits.parse() {
                        Ok(number) => {
                            state.floor(Exactness::Strict);
                            Json::Float(number)
                        }
                        Err(_) => return fail(ErrorKind::FloatType),
                    },
                    _ => return fail(ErrorKind::FloatType),
                };
                check_bounds(bounds, &value)
            }
            Node::Str {
                min_length,
                pattern,
            } => {
                let Json::Str(text) = input else {
                    return fail(ErrorKind::StringType);
                };
                if let Some(length) = min_length
                    && text.chars().count() < *length
                {
                    return fail(ErrorKind::StringTooShort(*length));
                }
                if let Some(pattern) = pattern
                    && !pattern.regex.is_match(text)
                {
                    return fail(ErrorKind::PatternMismatch(pattern.source.clone()));
                }
                Ok(input.clone())
            }
            Node::List(item) => {
                let Json::Array(values) = input else {
                    return fail(ErrorKind::ListType);
                };
                let mut output = Vec::with_capacity(values.len());
                let mut errors = Vec::new();
                for (index, value) in values.iter().enumerate() {
                    match self.node(item, value, state) {
                        Ok(valid) => output.push(valid),
                        Err(lines) => errors.extend(within(lines, Loc::Index(index))),
                    }
                }
                finish(Json::Array(output), errors)
            }
            Node::Dict { keys, values } => self.dict(keys, values, input, state),
            Node::Literal(expected) => {
                if expected.contains(input) {
                    Ok(input.clone())
                } else {
                    fail(ErrorKind::Expected(messages::expected(expected)))
                }
            }
            Node::Enum(members) => match members.iter().find(|member| same_value(member, input)) {
                Some(member) => {
                    state.floor(Exactness::Lax);
                    Ok(member.clone())
                }
                None => fail(ErrorKind::Expected(messages::expected(members))),
            },
            Node::Nullable(inner) => match input {
                Json::Null => Ok(Json::Null),
                _ => self.node(inner, input, state),
            },
            Node::Default { schema, .. } => self.node(schema, input, state),
            Node::Object { fields, extra } => self.object(fields, *extra, input, state),
            Node::Ref(name) => {
                let target = self
                    .refs
                    .get(name)
                    .expect("Schema::parse proved every ref resolves");
                self.node(target, input, state)
            }
            Node::Function { name, .. } => fail(ErrorKind::Unported(name.clone())),
            Node::Union(choices) => self.union(choices, input, state),
        }
    }

    fn dict(&self, keys: &Node, values: &Node, input: &Json, state: &mut State) -> Outcome {
        let Json::Object(entries) = input else {
            return fail(ErrorKind::ObjectType);
        };
        let mut output = Vec::with_capacity(entries.len());
        let mut errors = Vec::new();
        for (key, value) in entries {
            let valid_key = match self.node(keys, &Json::Str(key.clone()), state) {
                Ok(valid) => Some(valid),
                Err(lines) => {
                    for line in lines {
                        errors.push(
                            line.within(Loc::Key("[key]".into()))
                                .within(Loc::Key(key.clone())),
                        );
                    }
                    None
                }
            };
            let valid_value = match self.node(values, value, state) {
                Ok(valid) => Some(valid),
                Err(lines) => {
                    errors.extend(within(lines, Loc::Key(key.clone())));
                    None
                }
            };
            if let (Some(valid_key), Some(valid_value)) = (valid_key, valid_value) {
                output.push((key_text(valid_key), valid_value));
            }
        }
        finish(Json::Object(output), errors)
    }

    fn object(&self, fields: &[Field], extra: Extra, input: &Json, state: &mut State) -> Outcome {
        let Json::Object(entries) = input else {
            return fail(ErrorKind::ObjectType);
        };
        let mut output = Vec::with_capacity(fields.len());
        let mut errors = Vec::new();
        let mut used: Vec<&str> = Vec::new();
        for field in fields {
            let found = field
                .lookups
                .iter()
                .filter(|_| field.init)
                .find_map(|lookup| entries.iter().find(|(key, _)| key == lookup));
            let value = match found {
                Some((key, value)) => {
                    used.push(key);
                    match self.node(&field.schema, value, state) {
                        Ok(valid) => valid,
                        Err(lines) => {
                            errors.extend(within(lines, Loc::Key(key.clone())));
                            continue;
                        }
                    }
                }
                None => match &field.schema {
                    Node::Default { value, .. } => value.clone(),
                    _ => {
                        let name = field.lookups.first().unwrap_or(&field.name);
                        errors.push(
                            LineError::new(ErrorKind::Missing).within(Loc::Key(name.clone())),
                        );
                        continue;
                    }
                },
            };
            if !field.exclude {
                output.push((field.name.clone(), value));
            }
        }
        if extra == Extra::Forbid {
            for (key, _) in entries {
                if !used.contains(&key.as_str()) {
                    errors.push(
                        LineError::new(ErrorKind::ExtraForbidden).within(Loc::Key(key.clone())),
                    );
                }
            }
        }
        if errors.is_empty() {
            state.floor(Exactness::Lax);
            state.fields_set = Some(used.len());
        }
        finish(Json::Object(output), errors)
    }

    /// pydantic-core's smart union in strict mode: an exact match without a field count
    /// wins at once; otherwise the success with the most fields set, then the most
    /// exact, wins. With no success, every choice's errors under its label.
    fn union(&self, choices: &[(String, Node)], input: &Json, state: &mut State) -> Outcome {
        let previous = (state.exactness, state.fields_set);
        let mut best: Option<(Json, Exactness, Option<usize>)> = None;
        let mut errors = Vec::new();
        for (label, choice) in choices {
            state.exactness = Some(Exactness::Exact);
            state.fields_set = None;
            match self.node(choice, input, state) {
                Ok(valid) => {
                    if state.exactness == Some(Exactness::Exact) && state.fields_set.is_none() {
                        (state.exactness, state.fields_set) = previous;
                        return Ok(valid);
                    }
                    let exactness = state.exactness.unwrap_or(Exactness::Lax);
                    let fields_set = state.fields_set;
                    let better =
                        best.as_ref()
                            .is_none_or(|(_, best_exactness, best_fields)| {
                                match (*best_fields, fields_set) {
                                    (Some(current), Some(new)) if current != new => current < new,
                                    _ => *best_exactness < exactness,
                                }
                            });
                    if better {
                        best = Some((valid, exactness, fields_set));
                    }
                }
                Err(lines) => {
                    if best.is_none() {
                        errors.extend(within(lines, Loc::Key(label.clone())));
                    }
                }
            }
        }
        (state.exactness, state.fields_set) = previous;
        match best {
            Some((valid, exactness, fields_set)) => {
                state.floor(exactness);
                if fields_set.is_some() {
                    state.fields_set = fields_set;
                }
                Ok(valid)
            }
            None => Err(errors),
        }
    }
}

fn within(lines: Vec<LineError>, outer: Loc) -> impl Iterator<Item = LineError> {
    lines
        .into_iter()
        .map(move |line| line.within(outer.clone()))
}

fn finish(output: Json, errors: Vec<LineError>) -> Outcome {
    if errors.is_empty() {
        Ok(output)
    } else {
        Err(errors)
    }
}

/// A validated dict key as `dump_python(mode="json")` writes it.
fn key_text(key: Json) -> String {
    match key {
        Json::Str(text) | Json::Int(text) => text,
        other => crate::json::dumps(&other),
    }
}

/// Strict JSON enum lookup: the member whose value has the input's JSON type and value.
fn same_value(member: &Json, input: &Json) -> bool {
    match (member, input) {
        (Json::Str(left), Json::Str(right)) | (Json::Int(left), Json::Int(right)) => left == right,
        (Json::Float(left), Json::Float(right)) => left == right,
        _ => false,
    }
}

/// pydantic-core's constrained number checks, in its order: `le`, then `ge`, then `gt`.
fn check_bounds(bounds: &Bounds, value: &Json) -> Outcome {
    if let Some(le) = &bounds.le
        && compare(value, le) == Some(Ordering::Greater)
    {
        return fail(ErrorKind::LessThanEqual(messages::bound(le)));
    }
    if let Some(ge) = &bounds.ge
        && compare(value, ge) == Some(Ordering::Less)
    {
        return fail(ErrorKind::GreaterThanEqual(messages::bound(ge)));
    }
    if let Some(gt) = &bounds.gt
        && compare(value, gt) != Some(Ordering::Greater)
    {
        return fail(ErrorKind::GreaterThan(messages::bound(gt)));
    }
    Ok(value.clone())
}

/// Compares two numbers: integers exactly by their digits, otherwise as `f64`.
fn compare(left: &Json, right: &Json) -> Option<Ordering> {
    match (left, right) {
        (Json::Int(left), Json::Int(right)) => Some(compare_digits(left, right)),
        _ => as_f64(left)?.partial_cmp(&as_f64(right)?),
    }
}

fn as_f64(value: &Json) -> Option<f64> {
    match value {
        Json::Int(digits) => digits.parse().ok(),
        Json::Float(number) => Some(*number),
        _ => None,
    }
}

/// Orders two canonical decimal integers (no leading zeros, no `-0`).
fn compare_digits(left: &str, right: &str) -> Ordering {
    match (left.strip_prefix('-'), right.strip_prefix('-')) {
        (Some(left), Some(right)) => magnitude(right, left),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => magnitude(left, right),
    }
}

fn magnitude(left: &str, right: &str) -> Ordering {
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}
