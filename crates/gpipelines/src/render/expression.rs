//! Pure expressions and step conditions over the shared condition evaluator.
//!
//! Python evaluates both with `SafeExpressionEvaluator` and an exact helper set
//! (`renderer.py:18-25, 269-272, 414-418`); here the same names form an exact
//! [`FunctionSet`], so no other builtin (`list`, `dict`, `isinstance`) is called or named.

use std::future::Future;
use std::pin::pin;
use std::task::{Context as TaskContext, Poll, Waker};

use gobby_runtime::pystr;
use gobby_workflows::condition::value::{Builtin, Value as PyValue, call_builtin, truthy};
use gobby_workflows::condition::{
    self, Args, Cause, Condition, ConditionError, Deterministic, FunctionSet, HelperError,
    HelperFuture, Scope,
};
use gobby_workflows::normalize::python_source::{ast, parse_expression};
use serde_json::{Map, Value};

use super::host::project_file_exists;

const FILE_HELPER: &str = "project_file_exists";

/// `_PIPELINE_EVAL_FUNCS` (`renderer.py:18-25`).
fn pipeline_function(name: &str) -> bool {
    matches!(name, "len" | "bool" | "str" | "int" | "any" | "all")
}

/// The pipeline helpers plus `project_file_exists` (`renderer.py:414-417`).
fn condition_function(name: &str) -> bool {
    pipeline_function(name) || name == FILE_HELPER
}

fn refused(cause: Cause, reason: &'static str) -> ConditionError {
    ConditionError::Deterministic(Deterministic { cause, reason })
}

/// Variables read from a JSON context, plus the checkout probe when conditions allow it.
struct PipelineScope {
    variables: Vec<(String, PyValue)>,
    /// `Some` only for conditions: the context's `project_path` when it is a string.
    checkout: Option<Option<String>>,
}

impl PipelineScope {
    fn new(
        context: &Map<String, Value>,
        checkout: Option<Option<String>>,
    ) -> Result<Self, ConditionError> {
        let variables = context
            .iter()
            .map(|(name, value)| {
                PyValue::from_json(value)
                    .map(|value| (name.clone(), value))
                    .map_err(|_| refused(Cause::Value, "context value nests too deeply"))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            variables,
            checkout,
        })
    }
}

impl Scope for PipelineScope {
    fn variable(&self, name: &str) -> Option<PyValue> {
        self.variables
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }

    fn has_function(&self, name: &str) -> bool {
        name == FILE_HELPER && self.checkout.is_some()
    }

    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        let result = match (&self.checkout, name) {
            (Some(checkout), FILE_HELPER) => file_probe(checkout.as_deref(), args),
            _ => Err(HelperError::Exception),
        };
        Box::pin(std::future::ready(result))
    }
}

// `project_file_exists(relative_path)`: one string, by position or by name.
fn file_probe(checkout: Option<&str>, args: Args) -> Result<PyValue, HelperError> {
    let argument = match (args.positional.as_slice(), args.keywords.as_slice()) {
        ([argument], []) => argument,
        ([], [(name, argument)]) if name.as_ref() == "relative_path" => argument,
        _ => return Err(HelperError::Exception),
    };
    let PyValue::Str(relative) = argument else {
        return Err(HelperError::Exception);
    };
    Ok(PyValue::Bool(project_file_exists(checkout, relative)))
}

/// Poll `future` once. The evaluator awaits only helpers that complete immediately here, so a
/// pending poll is a refusal rather than a wait.
fn complete<T>(
    future: impl Future<Output = Result<T, ConditionError>>,
) -> Result<T, ConditionError> {
    let mut future = pin!(future);
    match future
        .as_mut()
        .poll(&mut TaskContext::from_waker(Waker::noop()))
    {
        Poll::Ready(result) => result,
        Poll::Pending => Err(refused(Cause::Helper, "helper did not complete")),
    }
}

fn evaluate(
    source: &str,
    functions: FunctionSet,
    mut scope: PipelineScope,
) -> Result<PyValue, ConditionError> {
    let condition = Condition::prepare(source, &functions)?;
    complete(condition.evaluate(&mut scope))
}

/// `SafeExpressionEvaluator(context, _PIPELINE_EVAL_FUNCS).evaluate_value(expression)`.
pub(super) fn evaluate_value(
    expression: &str,
    context: &Map<String, Value>,
) -> Result<PyValue, ConditionError> {
    let scope = PipelineScope::new(context, None)?;
    evaluate(expression, FunctionSet::exact(pipeline_function), scope)
}

/// A condition's truth over `scope`, with `project_file_exists` confined to `project_path`.
pub(super) fn evaluate_condition(
    condition: &str,
    scope: &Map<String, Value>,
    project_path: Option<&Value>,
) -> Result<bool, ConditionError> {
    let checkout = project_path
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_owned);
    let scope = PipelineScope::new(scope, Some(checkout))?;
    evaluate(condition, FunctionSet::exact(condition_function), scope).map(|value| truthy(&value))
}

/// The expression of a pure `${{ expr }}` value: the stripped text must start with `${{` and
/// end with `}}` (`re.fullmatch(r"\$\{\{\s*(.*?)\s*\}\}", value.strip(), re.DOTALL)`).
pub(super) fn pure_expression(value: &str) -> Option<&str> {
    let stripped = pystr::strip(value);
    if stripped.len() < 5 {
        return None;
    }
    let inner = stripped.strip_prefix("${{")?.strip_suffix("}}")?;
    Some(pystr::strip(inner))
}

/// Python's `str(value)`, or null for `None`.
pub(super) fn python_str(value: PyValue) -> Value {
    if matches!(value, PyValue::None) {
        return Value::Null;
    }
    call_builtin(Builtin::Str, vec![value], Vec::new()).map_or(Value::Null, |text| text.to_json())
}

/// The input an expression reads directly as `inputs.name` or `inputs['name']`
/// (`renderer.py:287-302`).
pub(super) fn direct_input_name(expression: &str) -> Option<String> {
    let normalized = condition::normalize(expression).ok()?;
    let tree = parse_expression(&normalized).ok()?;
    let (root, name) = match tree.expression() {
        ast::Expr::Attribute(node) => (&*node.value, node.attr.as_str().to_owned()),
        ast::Expr::Subscript(node) => match &*node.slice {
            ast::Expr::StringLiteral(literal) => (&*node.value, literal.value.to_str().to_owned()),
            _ => return None,
        },
        _ => return None,
    };
    match root {
        ast::Expr::Name(root) if root.id.as_str() == "inputs" => Some(name),
        _ => None,
    }
}

/// Python's `name in context.get("_string_inputs", ())` for a list or a mapping.
pub(super) fn is_string_input(context: &Map<String, Value>, name: &str) -> bool {
    match context.get("_string_inputs") {
        Some(Value::Array(names)) => names.iter().any(|item| item.as_str() == Some(name)),
        Some(Value::Object(names)) => names.contains_key(name),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, json};

    use super::{evaluate_condition, evaluate_value};

    // Python raises for a bare builtin name its helper set does not list; a context variable
    // of that name still resolves.
    #[test]
    fn unlisted_builtin_names_are_refused() {
        let empty = Map::new();
        for source in [
            "list",
            "isinstance",
            "dict",
            "str(dict)",
            "bool(list)",
            "False or list",
        ] {
            assert!(evaluate_value(source, &empty).is_err(), "{source}");
            assert!(
                evaluate_condition(source, &empty, None).is_err(),
                "{source}"
            );
        }
        // Python resolves names lazily, so a branch it never takes is never refused.
        assert_eq!(evaluate_condition("True or list", &empty, None), Ok(true));
        assert_eq!(
            evaluate_condition("False and dict", &empty, None),
            Ok(false)
        );
        assert!(evaluate_value("str(len)", &empty).is_ok());
        let mut shadowed = Map::new();
        shadowed.insert("list".to_owned(), json!([1]));
        assert_eq!(
            evaluate_value("len(list)", &shadowed).map(|value| value.to_json()),
            Ok(json!(1))
        );
    }
}
