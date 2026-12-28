//! Inspect task commit edits for raw project paths used as working directories.

use std::collections::HashSet;
use std::sync::LazyLock;

use gobby_core::admission::py_strip;
use regex::Regex;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{AnyNodeRef, ExceptHandler, Expr, Stmt};

use super::{field, sequence, touched_file_paths};
use crate::condition::helpers::bind;
use crate::condition::value::{Value, truthy};
use crate::condition::{Args, HelperError};
use crate::normalize::python_source::{DepthLimit, PythonSourceError, parse_module};

const TASK_COMMIT_PATHS: &[&str] = &[
    "src/gobby/mcp_proxy/tools/task_commits.py",
    "src/gobby/mcp_proxy/tools/tasks/_lifecycle_close.py",
    "src/gobby/mcp_proxy/tools/_lifecycle_close.py",
];
const SOURCE_FRAGMENT_KEYS: &[&str] = &[
    "content",
    "new_string",
    "newStr",
    "new_text",
    "newText",
    "replacement",
    "text",
];
static DIRECT_PROJECT_PATH_CWD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bcwd[\s\x1c-\x1f]*=[\s\x1c-\x1f]*(?:(?:str|Path)\([\s\x1c-\x1f]*)?project_path\b")
        .expect("project path cwd pattern compiles")
});

pub(in crate::condition::helpers) fn task_commit_project_path_allowlist_violation(
    args: &Args,
) -> Result<Value, HelperError> {
    let [event_data, tool_input] = bind(args, &["event_data", "tool_input"])?;
    if truthy(&event_data) && !matches!(event_data, Value::Dict(_)) {
        return Err(HelperError::Exception);
    }
    let canonical_paths = sequence(field(&event_data, "canonical_file_paths"))
        .iter()
        .chain(field(&event_data, "canonical_file_path"))
        .filter_map(|value| match value {
            Value::Str(path) => Some(path.as_ref()),
            _ => None,
        });
    let write_paths = touched_file_paths(&tool_input);
    let touches_guarded_file = canonical_paths
        .chain(write_paths.iter().map(String::as_str))
        .any(|path| {
            let normalized = path.replace('\\', "/");
            TASK_COMMIT_PATHS
                .iter()
                .any(|suffix| normalized.trim_start_matches(['.', '/']).ends_with(*suffix))
        });
    Ok(Value::Bool(
        touches_guarded_file && payload_uses_raw_project_path_cwd(&tool_input)?,
    ))
}

fn payload_uses_raw_project_path_cwd(tool_input: &Value) -> Result<bool, HelperError> {
    let mut pending = vec![tool_input];
    while let Some(value) = pending.pop() {
        if matches!(value, Value::Dict(_)) {
            for key in SOURCE_FRAGMENT_KEYS {
                if let Some(Value::Str(source)) = field(value, key)
                    && !py_strip(source).is_empty()
                    && source_uses_raw_project_path_cwd(source)?
                {
                    return Ok(true);
                }
            }
            for key in ["edits", "changes"] {
                pending.extend(sequence(field(value, key)).iter().rev());
            }
        } else {
            pending.extend(sequence(Some(value)).iter().rev());
        }
    }
    Ok(false)
}

fn source_uses_raw_project_path_cwd(source: &str) -> Result<bool, HelperError> {
    let dedented = dedent_source_fragment(source);
    let parse = |candidate: &str| match parse_module(candidate) {
        Ok(module) => Ok(Some(statements_use_raw_project_path_cwd(
            module.body(),
            HashSet::from(["project_path"]),
        ))),
        // Python reports its tokenizer depth ceilings as SyntaxError or IndentationError.
        Err(
            PythonSourceError::Syntax { .. }
            | PythonSourceError::UnsupportedSyntax { .. }
            | PythonSourceError::Depth {
                limit:
                    DepthLimit::Brackets
                    | DepthLimit::Indentation
                    | DepthLimit::InterpolatedStrings
                    | DepthLimit::FormatSpec,
            },
        ) => Ok(None),
        Err(_) => Err(HelperError::Exception),
    };
    if let Some(result) = parse(&dedented)? {
        return Ok(result);
    }
    let mut wrapped = String::from("def _guard_fragment():\n");
    for line in dedented.split_inclusive('\n') {
        if !py_strip(line).is_empty() {
            wrapped.push_str("    ");
        }
        wrapped.push_str(line);
    }
    Ok(parse(&wrapped)?.unwrap_or_else(|| DIRECT_PROJECT_PATH_CWD.is_match(source)))
}

fn dedent_source_fragment(source: &str) -> String {
    let indent = source
        .split('\n')
        .filter(|line| !line.trim_matches([' ', '\t']).is_empty())
        .map(|line| &line[..line.len() - line.trim_start_matches([' ', '\t']).len()])
        .reduce(|left, right| {
            let common = left
                .bytes()
                .zip(right.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            &left[..common]
        })
        .unwrap_or("");
    source
        .split('\n')
        .map(|line| {
            if line.trim_matches([' ', '\t']).is_empty() {
                ""
            } else {
                &line[indent.len()..]
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn statements_use_raw_project_path_cwd<'a>(body: &'a [Stmt], mut names: HashSet<&'a str>) -> bool {
    for stmt in body {
        // Python checks the entire statement with inherited names before tracking
        // assignments separately within each nested body.
        if ast_contains(stmt.into(), |node| {
            let AnyNodeRef::ExprCall(call) = node else {
                return false;
            };
            call.arguments.keywords.iter().any(|keyword| {
                keyword
                    .arg
                    .as_ref()
                    .is_some_and(|arg| arg.as_str() == "cwd")
                    && uses_unresolved_name(&keyword.value, &names)
            })
        }) || nested_body_uses_raw_cwd(stmt, &names)
        {
            return true;
        }
        let (targets, value) = match stmt {
            Stmt::Assign(stmt) => (stmt.targets.as_slice(), Some(&*stmt.value)),
            Stmt::AnnAssign(stmt) => (std::slice::from_ref(&*stmt.target), stmt.value.as_deref()),
            Stmt::AugAssign(stmt) => (std::slice::from_ref(&*stmt.target), Some(&*stmt.value)),
            _ => continue,
        };
        let unresolved = value.is_some_and(|value| {
            !is_task_path_resolver(value) && uses_unresolved_name(value, &names)
        });
        let mut pending: Vec<_> = targets.iter().collect();
        while let Some(target) = pending.pop() {
            match target {
                Expr::Name(name) => {
                    if unresolved {
                        names.insert(name.id.as_str());
                    } else {
                        names.remove(name.id.as_str());
                    }
                }
                Expr::Tuple(tuple) => pending.extend(&tuple.elts),
                Expr::List(list) => pending.extend(&list.elts),
                _ => {}
            }
        }
    }
    false
}

fn nested_body_uses_raw_cwd<'a>(stmt: &'a Stmt, names: &HashSet<&'a str>) -> bool {
    let branch = |body: &'a [Stmt]| statements_use_raw_project_path_cwd(body, names.clone());
    match stmt {
        Stmt::FunctionDef(stmt) => {
            statements_use_raw_project_path_cwd(&stmt.body, HashSet::from(["project_path"]))
        }
        Stmt::If(stmt) => {
            branch(&stmt.body)
                || stmt
                    .elif_else_clauses
                    .iter()
                    .any(|clause| branch(&clause.body))
        }
        Stmt::For(stmt) => branch(&stmt.body) || branch(&stmt.orelse),
        Stmt::While(stmt) => branch(&stmt.body) || branch(&stmt.orelse),
        Stmt::With(stmt) => branch(&stmt.body),
        Stmt::Try(stmt) if !stmt.is_star => {
            branch(&stmt.body)
                || branch(&stmt.orelse)
                || branch(&stmt.finalbody)
                || stmt.handlers.iter().any(|handler| {
                    let ExceptHandler::ExceptHandler(handler) = handler;
                    branch(&handler.body)
                })
        }
        _ => false,
    }
}

fn is_task_path_resolver(value: &Expr) -> bool {
    let Expr::Call(call) = value else {
        return false;
    };
    let name = match &*call.func {
        Expr::Name(name) => name.id.as_str(),
        Expr::Attribute(attr) => attr.attr.as_str(),
        _ => return false,
    };
    matches!(name, "resolve_task_repo_path" | "_get_task_and_repo_path")
}

fn uses_unresolved_name(expr: &Expr, names: &HashSet<&str>) -> bool {
    ast_contains(
        expr.into(),
        |node| matches!(node, AnyNodeRef::ExprName(name) if names.contains(name.id.as_str())),
    )
}

fn ast_contains<'a>(
    root: AnyNodeRef<'a>,
    mut predicate: impl FnMut(AnyNodeRef<'a>) -> bool,
) -> bool {
    struct Children<'a>(Vec<AnyNodeRef<'a>>);
    impl<'a> SourceOrderVisitor<'a> for Children<'a> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if matches!(node, AnyNodeRef::Arguments(_)) {
                return TraversalSignal::Traverse;
            }
            self.0.push(node);
            TraversalSignal::Skip
        }
    }

    let mut children = Children(vec![root]);
    while let Some(node) = children.0.pop() {
        if predicate(node) {
            return true;
        }
        node.visit_source_order(&mut children);
    }
    false
}
