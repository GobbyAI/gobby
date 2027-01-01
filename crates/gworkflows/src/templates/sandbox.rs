//! The immutable sandbox: environment construction, data snapshots, Python string
//! conversion and the attribute refusals of Jinja2's `ImmutableSandboxedEnvironment`.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use gobby_runtime::pystr;
use minijinja::syntax::SyntaxConfig;
use minijinja::value::{Enumerator, Kwargs, Object, ObjectRepr, Rest, ValueKind};
use minijinja::{AutoEscape, Environment, Error, ErrorKind, State, UndefinedBehavior};
use serde_json::{Map, Value as Json};

use super::{DryHelper, HelperError, TemplateHelper, TemplateMode};
use super::{filters, nested_format};
use crate::condition::{Args, value::Value as ConditionValue};

type Value = minijinja::Value;

/// Builtin filters minijinja registers that Jinja2 does not.
const NON_JINJA_FILTERS: &[&str] = &["bool", "chain", "lines", "split", "zip"];
/// Builtin tests minijinja registers that Jinja2 does not.
const NON_JINJA_TESTS: &[&str] = &["endingwith", "int", "safe", "startingwith"];
/// Builtin globals minijinja registers that Jinja2 does not.
const NON_JINJA_GLOBALS: &[&str] = &["debug"];

/// Jinja2 builtin filters that the environment implements, in both modes.
pub(super) const JINJA_FILTERS: &[&str] = &[
    "abs",
    "attr",
    "batch",
    "capitalize",
    "count",
    "d",
    "default",
    "dictsort",
    "e",
    "escape",
    "filesizeformat",
    "first",
    "float",
    "format",
    "groupby",
    "indent",
    "int",
    "items",
    "join",
    "last",
    "length",
    "list",
    "lower",
    "map",
    "max",
    "min",
    "pprint",
    "random",
    "reject",
    "rejectattr",
    "replace",
    "reverse",
    "round",
    "safe",
    "select",
    "selectattr",
    "slice",
    "sort",
    "string",
    "striptags",
    "sum",
    "title",
    "tojson",
    "trim",
    "truncate",
    "unique",
    "upper",
    "urlencode",
];
/// Filters Python adds to the workflow renderer (`templates.py:87-89`).
pub(super) const RULE_FILTERS: &[&str] = &["regex_replace", "regex_search", "shlex_quote"];
/// The filter Python adds to the prompt renderer (`prompts/loader.py:127`).
pub(super) const PROMPT_FILTERS: &[&str] = &["untrusted"];
/// Jinja2 builtin tests that the environment implements.
pub(super) const JINJA_TESTS: &[&str] = &[
    "!=",
    "<",
    "<=",
    "==",
    ">",
    ">=",
    "boolean",
    "defined",
    "divisibleby",
    "eq",
    "equalto",
    "escaped",
    "even",
    "false",
    "filter",
    "float",
    "ge",
    "greaterthan",
    "gt",
    "in",
    "integer",
    "iterable",
    "le",
    "lessthan",
    "lower",
    "lt",
    "mapping",
    "ne",
    "none",
    "number",
    "odd",
    "sameas",
    "sequence",
    "string",
    "test",
    "true",
    "undefined",
    "upper",
];

/// Methods of Python's mutable builtins that Jinja2's immutable sandbox refuses
/// (`jinja2/sandbox.py` `_mutable_spec`). Sets and deques have no template value here.
const LIST_MUTATORS: &[&str] = &[
    "append", "clear", "extend", "insert", "pop", "remove", "reverse", "sort",
];
const DICT_MUTATORS: &[&str] = &["clear", "pop", "popitem", "setdefault", "update"];

pub(super) fn environment(mode: TemplateMode) -> Environment<'static> {
    let mut env = Environment::new();
    env.set_debug(false);
    env.set_auto_escape_callback(|_| AutoEscape::None);
    let mut syntax = SyntaxConfig::builder();
    if mode != TemplateMode::Prompt {
        syntax.trim_blocks(true).lstrip_blocks(true);
    }
    env.set_syntax(syntax.build().expect("default delimiters are valid"));
    env.set_undefined_behavior(match mode {
        TemplateMode::Rule => UndefinedBehavior::Lenient,
        TemplateMode::Prompt | TemplateMode::StrictWorkflow => UndefinedBehavior::Strict,
    });
    for name in NON_JINJA_FILTERS {
        env.remove_filter(name);
    }
    for name in NON_JINJA_TESTS {
        env.remove_test(name);
    }
    for name in NON_JINJA_GLOBALS {
        env.remove_global(name);
    }
    filters::register_jinja_filters(&mut env);
    match mode {
        TemplateMode::Rule | TemplateMode::StrictWorkflow => {
            filters::register_rule_filters(&mut env);
        }
        TemplateMode::Prompt => filters::register_prompt_filters(&mut env),
    }
    env.set_formatter(format_output);
    env.set_unknown_method_callback(sandboxed_method);
    env
}

// Python writes `str(value)`; strict mode refuses an undefined value.
fn format_output(
    out: &mut minijinja::Output,
    state: &mut State,
    value: &Value,
) -> Result<(), Error> {
    if value.is_undefined() {
        if state.undefined_behavior() == UndefinedBehavior::Strict {
            return Err(Error::new(ErrorKind::UndefinedError, "undefined value"));
        }
        return Ok(());
    }
    out.write_str(&py_str(value))
        .map_err(|_| Error::new(ErrorKind::WriteFailure, "could not write output"))
}

/// Every dunder name is a real attribute of Python's builtins, which the sandbox treats as
/// private.
fn private(name: &str) -> bool {
    name.len() > 4 && name.starts_with("__") && name.ends_with("__")
}

fn mutates(owner: &Value, name: &str) -> bool {
    match owner.kind() {
        ValueKind::Seq => LIST_MUTATORS.contains(&name),
        ValueKind::Map => DICT_MUTATORS.contains(&name),
        _ => false,
    }
}

/// Whether Python answers `name` of `owner` with its unsafe undefined value. A subscript
/// (`item`) reads a mapping's key first; an attribute finds a method before a key. An unknown
/// owner can only be judged by a private name.
pub(super) fn unsafe_name(owner: Option<&Value>, name: &str, item: bool) -> bool {
    let key = owner.is_some_and(|owner| {
        owner.kind() == ValueKind::Map
            && owner
                .get_attr(name)
                .is_ok_and(|value| !value.is_undefined())
    });
    (private(name) && !key) || (owner.is_some_and(|owner| mutates(owner, name)) && !(item && key))
}

/// Jinja2's text for an unsafe attribute.
pub(super) fn refusal(owner: Option<&Value>, name: &str) -> String {
    format!(
        "access to attribute {} of {} object is unsafe.",
        pystr::repr(name),
        pystr::repr(owner.map_or("unknown", py_type_name))
    )
}

pub(super) fn sandboxed_method(
    state: &mut State,
    value: &Value,
    name: &str,
    args: &[Value],
) -> Result<Value, Error> {
    if private(name) || mutates(value, name) {
        return Err(security(refusal(Some(value), name)));
    }
    if name == "format"
        && state.undefined_behavior() == UndefinedBehavior::Lenient
        && let Some(text) = value.as_str()
        && let Some(detail) = nested_format::refused_field(text, args)
    {
        return Err(security(detail));
    }
    // Jinja's StrictUndefined raises its undefined error on any attribute, methods included.
    if value.is_undefined() && state.undefined_behavior() == UndefinedBehavior::Strict {
        return Err(Error::new(ErrorKind::UndefinedError, "undefined value"));
    }
    // Python resolves fields nested in a format spec; minijinja's formatter does not parse them.
    if name == "format"
        && let Some(text) = value.as_str()
        && let Some(expanded) = nested_format::expand(text, args)?
    {
        return minijinja_contrib::pycompat::unknown_method_callback(
            state,
            &Value::from(expanded),
            name,
            args,
        );
    }
    minijinja_contrib::pycompat::unknown_method_callback(state, value, name, args)
}

/// A typed cause attached to a render error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Marker {
    Security(String),
    Deadline,
    ToolInputUnavailable(String),
    HelperUnavailable(String),
}

impl fmt::Display for Marker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Security(detail)
            | Self::ToolInputUnavailable(detail)
            | Self::HelperUnavailable(detail) => formatter.write_str(detail),
            Self::Deadline => formatter.write_str("database deadline exceeded"),
        }
    }
}

impl std::error::Error for Marker {}

fn security(detail: String) -> Error {
    Error::new(ErrorKind::InvalidOperation, detail.clone()).with_source(Marker::Security(detail))
}

/// The typed cause of `error`, read from its source chain.
pub(super) fn marker(error: &Error) -> Option<Marker> {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(marker) = cause.downcast_ref::<Marker>() {
            return Some(marker.clone());
        }
        source = cause.source();
    }
    None
}

/// The render context: a snapshot of the caller's data with helpers merged over it.
pub(super) fn context(data: &Map<String, Json>, helpers: &[(&str, TemplateHelper)]) -> Value {
    context_with_bindings(
        data,
        helpers
            .iter()
            .map(|(name, helper)| (*name, helper_value(Arc::clone(helper)))),
    )
}

/// The render context of a bounded render: a snapshot of the caller's data with dry helpers
/// merged over it.
pub(super) fn dry_context(data: &Map<String, Json>, helpers: &[(&str, DryHelper)]) -> Value {
    context_with_bindings(
        data,
        helpers
            .iter()
            .map(|(name, helper)| (*name, dry_helper_value(Arc::clone(helper)))),
    )
}

pub(super) fn context_with_bindings<'a>(
    data: &Map<String, Json>,
    bindings: impl IntoIterator<Item = (&'a str, Value)>,
) -> Value {
    let mut entries: Vec<(String, Value)> = data
        .iter()
        .map(|(key, value)| (key.clone(), from_json(value)))
        .collect();
    for (name, callable) in bindings {
        match entries.iter_mut().find(|(key, _)| key == name) {
            Some(entry) => entry.1 = callable,
            None => entries.push((name.to_owned(), callable)),
        }
    }
    Value::from_object(Mapping::new(entries))
}

/// Under StrictUndefined, Jinja raises its undefined error for an undefined helper argument.
fn refuse_strict_undefined(state: &State, args: &[Value], kwargs: &Kwargs) -> Result<(), Error> {
    let undefined = args.iter().any(Value::is_undefined)
        || kwargs.args().any(|name| {
            kwargs
                .peek::<Value>(name)
                .is_ok_and(|value| value.is_undefined())
        });
    if undefined && state.undefined_behavior() == UndefinedBehavior::Strict {
        return Err(Error::new(ErrorKind::UndefinedError, "undefined value"));
    }
    Ok(())
}

fn helper_value(helper: TemplateHelper) -> Value {
    Value::from_function(
        move |state: &State, args: Rest<Value>, kwargs: Kwargs| -> Result<Value, Error> {
            refuse_strict_undefined(state, &args, &kwargs)?;
            kwargs.assert_all_used()?;
            let args = args.iter().map(to_json).collect::<Result<Vec<_>, _>>()?;
            helper_result(helper(&args))
        },
    )
}

/// A dry helper reads no argument value, so neither an undefined argument nor a keyword stops
/// the call before its shape is judged, as Python's dry wrapper binds before anything else.
fn dry_helper_value(helper: DryHelper) -> Value {
    Value::from_function(
        move |args: Rest<Value>, kwargs: Kwargs| -> Result<Value, Error> {
            let keywords: Vec<&str> = kwargs.args().collect();
            helper_result(Err(helper(args.len(), &keywords)))
        },
    )
}

pub(super) fn scoped_helper(
    helper: impl Fn(Args) -> Result<Json, HelperError> + Send + Sync + 'static,
) -> Value {
    Value::from_function(move |state: &State, args: Rest<Value>, kwargs: Kwargs| {
        refuse_strict_undefined(state, &args, &kwargs)?;
        let positional = args.iter().map(condition_value).collect::<Result<_, _>>()?;
        let keywords = kwargs
            .args()
            .map(|name| {
                Ok((
                    Arc::from(name),
                    condition_value(&kwargs.get::<Value>(name)?)?,
                ))
            })
            .collect::<Result<_, Error>>()?;
        helper_result(helper(Args {
            positional,
            keywords,
        }))
    })
}

fn condition_value(value: &Value) -> Result<ConditionValue, Error> {
    ConditionValue::from_json(&to_json(value)?)
        .map_err(|_| Error::new(ErrorKind::InvalidOperation, "invalid helper argument"))
}

fn helper_result(result: Result<Json, HelperError>) -> Result<Value, Error> {
    match result {
        Ok(value) => Ok(from_json(&value)),
        Err(HelperError::DeadlineExceeded) => Err(Error::new(
            ErrorKind::InvalidOperation,
            "database deadline exceeded",
        )
        .with_source(Marker::Deadline)),
        Err(HelperError::ToolInputUnavailable(detail)) => {
            Err(Error::new(ErrorKind::InvalidOperation, detail.clone())
                .with_source(Marker::ToolInputUnavailable(detail)))
        }
        Err(HelperError::Unavailable(detail)) => {
            Err(Error::new(ErrorKind::InvalidOperation, detail.clone())
                .with_source(Marker::HelperUnavailable(detail)))
        }
        Err(HelperError::Failed(detail)) => Err(Error::new(ErrorKind::InvalidOperation, detail)),
    }
}

/// Convert caller data into an immutable template value, keeping key order.
pub(super) fn from_json(value: &Json) -> Value {
    match value {
        Json::Null => Value::from(()),
        Json::Bool(flag) => Value::from(*flag),
        Json::Number(number) => {
            if let Some(int) = number.as_i64() {
                Value::from(int)
            } else if let Some(int) = number.as_u64() {
                Value::from(int)
            } else {
                Value::from(number.as_f64().unwrap_or(f64::NAN))
            }
        }
        Json::String(text) => Value::from(text.as_str()),
        Json::Array(items) => Value::from(items.iter().map(from_json).collect::<Vec<_>>()),
        Json::Object(fields) => Value::from_object(Mapping::new(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), from_json(value)))
                .collect(),
        )),
    }
}

fn to_json(value: &Value) -> Result<Json, Error> {
    Ok(match value.kind() {
        ValueKind::None => Json::Null,
        ValueKind::Bool => Json::Bool(value.is_true()),
        ValueKind::Number if value.is_integer() => match i64::try_from(value.clone()) {
            Ok(int) => Json::from(int),
            Err(_) => Json::from(u64::try_from(value.clone())?),
        },
        ValueKind::Number => Json::from(f64::try_from(value.clone())?),
        ValueKind::String => Json::String(value.as_str().unwrap_or_default().to_owned()),
        ValueKind::Seq | ValueKind::Iterable => Json::Array(
            value
                .try_iter()?
                .map(|item| to_json(&item))
                .collect::<Result<_, _>>()?,
        ),
        ValueKind::Map => {
            let mut fields = Map::new();
            for key in value.try_iter()? {
                let item = value.get_item(&key)?;
                fields.insert(py_str(&key), to_json(&item)?);
            }
            Json::Object(fields)
        }
        _ => {
            return Err(Error::new(
                ErrorKind::InvalidOperation,
                format!("cannot pass a {} value to a helper", py_type_name(value)),
            ));
        }
    })
}

/// An ordered, read-only mapping.
#[derive(Debug)]
struct Mapping {
    entries: Vec<(String, Value)>,
    index: HashMap<String, usize>,
}

impl Mapping {
    fn new(entries: Vec<(String, Value)>) -> Self {
        let index = entries
            .iter()
            .enumerate()
            .map(|(position, (key, _))| (key.clone(), position))
            .collect();
        Self { entries, index }
    }
}

impl Object for Mapping {
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        ObjectRepr::Map
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        let position = self.index.get(key.as_str()?)?;
        Some(self.entries[*position].1.clone())
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Values(
            self.entries
                .iter()
                .map(|(key, _)| Value::from(key.as_str()))
                .collect(),
        )
    }

    fn enumerator_len(self: &Arc<Self>) -> Option<usize> {
        Some(self.entries.len())
    }
}

/// Python's `type(value).__name__` for a template value.
pub(super) fn py_type_name(value: &Value) -> &'static str {
    match value.kind() {
        ValueKind::Undefined => "Undefined",
        ValueKind::None => "NoneType",
        ValueKind::Bool => "bool",
        ValueKind::Number if value.is_integer() => "int",
        ValueKind::Number => "float",
        ValueKind::String => "str",
        ValueKind::Bytes => "bytes",
        ValueKind::Seq => "list",
        ValueKind::Map => "dict",
        ValueKind::Iterable => "generator",
        _ => "object",
    }
}

/// Python's `str(value)`.
pub(super) fn py_str(value: &Value) -> String {
    match value.kind() {
        ValueKind::Undefined => String::new(),
        ValueKind::String => value.as_str().unwrap_or_default().to_owned(),
        _ => py_repr(value),
    }
}

/// Python's `repr(value)` for the value kinds a snapshot or a filter produces.
fn py_repr(value: &Value) -> String {
    match value.kind() {
        ValueKind::Undefined => String::new(),
        ValueKind::None => "None".into(),
        ValueKind::Bool if value.is_true() => "True".into(),
        ValueKind::Bool => "False".into(),
        ValueKind::Number if value.is_integer() => value.to_string(),
        ValueKind::Number => {
            f64::try_from(value.clone()).map_or_else(|_| value.to_string(), float_repr)
        }
        ValueKind::String => pystr::repr(value.as_str().unwrap_or_default()),
        ValueKind::Seq => match value.try_iter() {
            Ok(items) => format!(
                "[{}]",
                items
                    .map(|item| py_repr(&item))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Err(_) => value.to_string(),
        },
        ValueKind::Map => match value.try_iter() {
            Ok(keys) => format!(
                "{{{}}}",
                keys.map(|key| {
                    let item = value.get_item(&key).unwrap_or_default();
                    format!("{}: {}", py_repr(&key), py_repr(&item))
                })
                .collect::<Vec<_>>()
                .join(", ")
            ),
            Err(_) => value.to_string(),
        },
        _ => value.to_string(),
    }
}

/// Python's `repr(float)`: shortest round-trip digits, positional between 1e-4
/// and 1e16, otherwise scientific with a signed two-digit exponent.
fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.into();
    }
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("exponent format always has an exponent");
    let exponent: i32 = exponent.parse().expect("exponent is an integer");
    let (sign, mantissa) = mantissa
        .strip_prefix('-')
        .map_or(("", mantissa), |rest| ("-", rest));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    if (-4..16).contains(&exponent) {
        let point = exponent + 1;
        let body = if point <= 0 {
            format!("0.{}{digits}", "0".repeat(point.unsigned_abs() as usize))
        } else if point as usize >= digits.len() {
            format!("{digits}{}.0", "0".repeat(point as usize - digits.len()))
        } else {
            let (whole, fraction) = digits.split_at(point as usize);
            format!("{whole}.{fraction}")
        };
        return format!("{sign}{body}");
    }
    let (first, rest) = digits.split_at(1);
    let mantissa = if rest.is_empty() {
        first.to_owned()
    } else {
        format!("{first}.{rest}")
    };
    let exponent_sign = if exponent < 0 { '-' } else { '+' };
    format!(
        "{sign}{mantissa}e{exponent_sign}{:02}",
        exponent.unsigned_abs()
    )
}
