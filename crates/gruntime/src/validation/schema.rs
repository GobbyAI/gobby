//! The carrier's schema nodes, parsed once into the tree the interpreter walks.

use std::collections::{BTreeSet, HashMap};

use regex::Regex;

use crate::json::Json;

/// The embedded carrier does not match the node shapes this port reads.
#[derive(Debug, thiserror::Error)]
#[error("validation carrier: {0}")]
pub struct SchemaError(String);

impl SchemaError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        SchemaError(message.into())
    }
}

fn error<T>(message: impl Into<String>) -> Result<T, SchemaError> {
    Err(SchemaError::new(message))
}

pub(crate) fn member<'a>(object: &'a Json, name: &str) -> Option<&'a Json> {
    match object {
        Json::Object(entries) => entries
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value),
        _ => None,
    }
}

pub(crate) fn required<'a>(object: &'a Json, name: &str) -> Result<&'a Json, SchemaError> {
    member(object, name).ok_or_else(|| SchemaError(format!("missing {name:?}")))
}

pub(crate) fn text<'a>(object: &'a Json, name: &str) -> Result<&'a str, SchemaError> {
    match required(object, name)? {
        Json::Str(value) => Ok(value),
        _ => error(format!("{name:?} is not a string")),
    }
}

pub(crate) fn items<'a>(object: &'a Json, name: &str) -> Result<&'a [Json], SchemaError> {
    match required(object, name)? {
        Json::Array(values) => Ok(values),
        _ => error(format!("{name:?} is not an array")),
    }
}

fn flag(object: &Json, name: &str, default: bool) -> Result<bool, SchemaError> {
    match member(object, name) {
        None => Ok(default),
        Some(Json::Bool(value)) => Ok(*value),
        Some(_) => error(format!("{name:?} is not a boolean")),
    }
}

/// How an object node treats keys no field claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Extra {
    Forbid,
    Ignore,
}

/// `ge`, `gt` and `le` on a number node.
#[derive(Debug, Clone, Default)]
pub(crate) struct Bounds {
    pub(crate) ge: Option<Json>,
    pub(crate) gt: Option<Json>,
    pub(crate) le: Option<Json>,
}

/// A string node's `pattern`, compiled with the Rust `regex` engine pydantic-core uses.
#[derive(Debug, Clone)]
pub(crate) struct Pattern {
    pub(crate) source: String,
    pub(crate) regex: Regex,
}

/// One model or dataclass field.
#[derive(Debug, Clone)]
pub(crate) struct Field {
    pub(crate) name: String,
    /// The input keys tried in order; the first names the field in errors.
    pub(crate) lookups: Vec<String>,
    pub(crate) schema: Node,
    /// `serialization_exclude`: validated, then left out of the dump.
    pub(crate) exclude: bool,
    /// A dataclass `init=False` field never reads the input.
    pub(crate) init: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum Node {
    Any,
    Bool,
    Int(Bounds),
    Float(Bounds),
    Str {
        min_length: Option<usize>,
        pattern: Option<Pattern>,
    },
    List(Box<Node>),
    Dict {
        keys: Box<Node>,
        values: Box<Node>,
    },
    Literal(Vec<Json>),
    Enum(Vec<Json>),
    Nullable(Box<Node>),
    Default {
        schema: Box<Node>,
        value: Json,
    },
    /// A model or dataclass: both validate a JSON object field by field.
    Object {
        fields: Vec<Field>,
        extra: Extra,
    },
    Ref(String),
    /// A validator function around `schema`: a before function sees the raw input,
    /// an after function the validated value.
    Function {
        name: String,
        before: bool,
        schema: Box<Node>,
    },
    Union(Vec<(String, Node)>),
}

/// One serialized core schema: its root node, the nodes it names by `ref`, and the
/// validator functions reachable from the root.
#[derive(Debug)]
pub(crate) struct Schema {
    pub(crate) root: Node,
    pub(crate) refs: HashMap<String, Node>,
    pub(crate) functions: BTreeSet<String>,
}

impl Schema {
    pub(crate) fn parse(json: &Json) -> Result<Self, SchemaError> {
        let mut refs = HashMap::new();
        let root = node(json, &mut refs)?;
        let mut functions = BTreeSet::new();
        let mut seen = BTreeSet::new();
        walk(&root, &refs, &mut seen, &mut functions)?;
        for name in refs.keys() {
            if seen.insert(name.clone()) {
                walk(
                    &refs[name],
                    &refs,
                    &mut BTreeSet::new(),
                    &mut BTreeSet::new(),
                )?;
            }
        }
        Ok(Schema {
            root,
            refs,
            functions,
        })
    }
}

/// Collects the functions reachable from `node`, and proves every `Ref` resolves.
fn walk(
    node: &Node,
    refs: &HashMap<String, Node>,
    seen: &mut BTreeSet<String>,
    functions: &mut BTreeSet<String>,
) -> Result<(), SchemaError> {
    match node {
        Node::Any
        | Node::Bool
        | Node::Int(_)
        | Node::Float(_)
        | Node::Str { .. }
        | Node::Literal(_)
        | Node::Enum(_) => Ok(()),
        Node::List(inner) | Node::Nullable(inner) | Node::Default { schema: inner, .. } => {
            walk(inner, refs, seen, functions)
        }
        Node::Dict { keys, values } => {
            walk(keys, refs, seen, functions)?;
            walk(values, refs, seen, functions)
        }
        Node::Object { fields, .. } => fields
            .iter()
            .try_for_each(|field| walk(&field.schema, refs, seen, functions)),
        Node::Ref(name) => {
            let Some(target) = refs.get(name) else {
                return error(format!("unresolved ref {name:?}"));
            };
            if seen.insert(name.clone()) {
                walk(target, refs, seen, functions)?;
            }
            Ok(())
        }
        Node::Function { name, schema, .. } => {
            functions.insert(name.clone());
            walk(schema, refs, seen, functions)
        }
        Node::Union(choices) => choices
            .iter()
            .try_for_each(|(_, choice)| walk(choice, refs, seen, functions)),
    }
}

fn child(
    json: &Json,
    name: &str,
    refs: &mut HashMap<String, Node>,
) -> Result<Box<Node>, SchemaError> {
    match member(json, name) {
        Some(inner) => node(inner, refs).map(Box::new),
        None => Ok(Box::new(Node::Any)),
    }
}

fn node(json: &Json, refs: &mut HashMap<String, Node>) -> Result<Node, SchemaError> {
    let kind = text(json, "type")?;
    let parsed = match kind {
        "any" => Node::Any,
        "bool" => Node::Bool,
        "int" => Node::Int(bounds(json)),
        "float" => Node::Float(bounds(json)),
        "str" => Node::Str {
            min_length: match member(json, "min_length") {
                None => None,
                Some(Json::Int(digits)) => match digits.parse() {
                    Ok(length) => Some(length),
                    Err(_) => return error(format!("min_length {digits} is out of range")),
                },
                Some(_) => return error("min_length is not an integer"),
            },
            pattern: match member(json, "pattern") {
                None => None,
                Some(Json::Str(source)) => match Regex::new(source) {
                    Ok(regex) => Some(Pattern {
                        source: source.clone(),
                        regex,
                    }),
                    Err(err) => return error(format!("pattern {source:?}: {err}")),
                },
                Some(_) => return error("pattern is not a string"),
            },
        },
        "list" => Node::List(child(json, "items_schema", refs)?),
        "dict" => Node::Dict {
            keys: child(json, "keys_schema", refs)?,
            values: child(json, "values_schema", refs)?,
        },
        "literal" => {
            let expected = items(json, "expected")?;
            // Only string literals are measured; pydantic-core matches other kinds
            // with Python's `==` (`Literal[1]` accepts `true`).
            if !expected.iter().all(|value| matches!(value, Json::Str(_))) {
                return error("a literal expects a non-string value");
            }
            Node::Literal(expected.to_vec())
        }
        "enum" => Node::Enum(items(json, "members")?.to_vec()),
        "nullable" => Node::Nullable(child(json, "schema", refs)?),
        "default" => Node::Default {
            schema: child(json, "schema", refs)?,
            value: required(json, "default")?.clone(),
        },
        "model" => object(json, "model-fields", refs)?,
        "dataclass" => object(json, "dataclass-args", refs)?,
        "definitions" => {
            for definition in items(json, "definitions")? {
                node(definition, refs)?;
            }
            return node(required(json, "schema")?, refs);
        }
        "definition-ref" => Node::Ref(text(json, "schema_ref")?.to_string()),
        "function-before" | "function-after" => Node::Function {
            name: text(json, "function")?.to_string(),
            before: kind == "function-before",
            schema: child(json, "schema", refs)?,
        },
        "union" => Node::Union(
            items(json, "choices")?
                .iter()
                .map(|choice| {
                    Ok((
                        text(choice, "label")?.to_string(),
                        node(required(choice, "schema")?, refs)?,
                    ))
                })
                .collect::<Result<_, SchemaError>>()?,
        ),
        other => return error(format!("unsupported node type {other:?}")),
    };
    if let Some(Json::Str(name)) = member(json, "ref") {
        refs.insert(name.clone(), parsed.clone());
    }
    Ok(parsed)
}

fn bounds(json: &Json) -> Bounds {
    Bounds {
        ge: member(json, "ge").cloned(),
        gt: member(json, "gt").cloned(),
        le: member(json, "le").cloned(),
    }
}

/// A model (`model-fields` inside) or dataclass (`dataclass-args` inside). A
/// before or after model validator wraps the fields node inside the model node.
fn object(
    json: &Json,
    inner_kind: &str,
    refs: &mut HashMap<String, Node>,
) -> Result<Node, SchemaError> {
    let mut inner = required(json, "schema")?;
    let mut wrappers = Vec::new();
    loop {
        let before = match text(inner, "type")? {
            "function-before" => true,
            "function-after" => false,
            _ => break,
        };
        wrappers.push((text(inner, "function")?.to_string(), before));
        inner = required(inner, "schema")?;
    }
    let fields = object_fields(json, inner, inner_kind, refs)?;
    Ok(wrappers
        .into_iter()
        .rev()
        .fold(fields, |schema, (name, before)| Node::Function {
            name,
            before,
            schema: Box::new(schema),
        }))
}

fn object_fields(
    json: &Json,
    inner: &Json,
    inner_kind: &str,
    refs: &mut HashMap<String, Node>,
) -> Result<Node, SchemaError> {
    if text(inner, "type")? != inner_kind {
        return error(format!("expected {inner_kind:?} inside an object node"));
    }
    let extra = match text(json, "extraBehavior")? {
        "forbid" => Extra::Forbid,
        "ignore" => Extra::Ignore,
        other => return error(format!("unsupported extra behavior {other:?}")),
    };
    let by_alias = flag(json, "validateByAlias", true)?;
    let by_name = flag(json, "validateByName", false)?;
    let fields = items(inner, "fields")?
        .iter()
        .map(|entry| {
            let name = text(entry, "name")?.to_string();
            let mut lookups = Vec::new();
            let alias = match member(entry, "validation_alias") {
                None => None,
                Some(Json::Str(alias)) => Some(alias.clone()),
                Some(_) => return error(format!("field {name:?} has a non-string alias")),
            };
            match alias {
                Some(alias) => {
                    if by_alias {
                        lookups.push(alias);
                    }
                    if by_name || !by_alias {
                        lookups.push(name.clone());
                    }
                }
                None => lookups.push(name.clone()),
            }
            Ok(Field {
                schema: node(required(entry, "schema")?, refs)?,
                exclude: flag(entry, "serialization_exclude", false)?,
                init: flag(entry, "init", true)?,
                name,
                lookups,
            })
        })
        .collect::<Result<_, SchemaError>>()?;
    Ok(Node::Object { fields, extra })
}
