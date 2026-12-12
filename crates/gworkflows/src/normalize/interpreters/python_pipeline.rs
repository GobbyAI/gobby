//! Classification for inline Python diagnostics and pipeline stages
//! (`_python_pipeline_classifier.py`).
//!
//! A script is read-only when every node passes the allowlist proof in `python_safety`.
//! Explicit filesystem mutations and reflection escapes are classified separately from
//! unsupported dynamic execution. Each analysis walks the tree once, breadth-first in
//! CPython's order, so mutation targets come out in the order Python reports them.

use std::collections::{HashMap, HashSet};

use ruff_python_ast::{Expr, Identifier, Pattern, Stmt, TypeParam};

use super::python_ast::{Node, Walked, attribute_name, callee_of, receiver_of, walk};
use super::python_mutation::{
    Bindings, FILESYSTEM_MUTATION_METHODS, OPEN_READ_MODES, PathValues, call_name,
    canonical_imported_name, imported_bindings, is_read_only_open_call, is_read_only_zipfile_call,
    literal_path, literal_path_call, mutation_call_targets,
};
use super::python_safety::{
    BUILTINS, METHODS, PIPELINE_MODULES, PURE_MODULES, STREAM_CALLS, has_dunder_name, is_blocked,
    is_pure_module_attribute, is_reserved, safe_callbacks, safe_node,
};
use crate::normalize::commands::shell_command_name;
use crate::normalize::interpreter_segments::{PythonExecution, PythonMutationEvidence};
use crate::normalize::python_source::parse_module;

const REFLECTION_ESCAPE_NAMES: &[&str] = &[
    "__import__",
    "attrgetter",
    "compile",
    "delattr",
    "eval",
    "exec",
    "getattr",
    "setattr",
];
/// Namespace handles rebind names without a binding site the tree can count.
const NAMESPACE_ESCAPE_NAMES: &[&str] = &["f_globals", "f_locals", "globals", "locals", "vars"];
const METADATA_DUNDER_ATTRIBUTES: &[&str] = &[
    "__doc__",
    "__file__",
    "__module__",
    "__name__",
    "__version__",
];
/// These properties hold detached strings or parts; other properties may retain a Path.
const PATH_INSPECTION_ATTRIBUTES: &[&str] = &[
    "anchor", "drive", "name", "parts", "root", "stem", "suffix", "suffixes",
];
/// With `FILESYSTEM_MUTATION_METHODS`, the methods whose direct call keeps a Path from
/// escaping its receiver. A bound method itself exposes its receiver through `__self__`.
const PATH_NONESCAPING_METHODS: &[&str] = &[
    "as_posix",
    "as_uri",
    "exists",
    "full_match",
    "group",
    "is_absolute",
    "is_block_device",
    "is_char_device",
    "is_dir",
    "is_fifo",
    "is_file",
    "is_mount",
    "is_relative_to",
    "is_reserved",
    "is_socket",
    "is_symlink",
    "lstat",
    "match",
    "open",
    "owner",
    "read_bytes",
    "read_text",
    "samefile",
    "stat",
];
/// Modules whose writers a literal mutation target may come from.
const TRUSTED_WRITER_MODULES: &[&str] = &[
    "pathlib",
    "os",
    "shutil",
    "zipfile",
    "xml.etree.ElementTree",
];
const KNOWN_PARSER_CALLS: &[&str] = &[
    "json.load",
    "json.loads",
    "json.dumps",
    "xml.etree.ElementTree.fromstring",
];

const UNKNOWN_SCOPE_MUTATION: PythonMutationEvidence = PythonMutationEvidence {
    targets: None,
    unverified: false,
};

type Counts<'a> = HashMap<&'a str, usize>;

/// `_inline_interpreter_parts`: the interpreter invocation, past a `uv run` wrapper.
pub(in crate::normalize) fn inline_interpreter_parts(parts: &[String]) -> Vec<String> {
    let Some(first) = parts.first() else {
        return Vec::new();
    };
    if shell_command_name(first) != "uv" || parts.get(1).map(String::as_str) != Some("run") {
        return parts.to_vec();
    }
    parts
        .iter()
        .skip(2)
        .position(|part| {
            matches!(
                shell_command_name(part),
                "python" | "python3" | "node" | "ruby"
            )
        })
        .map_or_else(Vec::new, |offset| parts[offset + 2..].to_vec())
}

/// `_python_inline_script`: the `-c` program of a Python invocation.
fn python_inline_script(parts: &[String]) -> Option<String> {
    let interpreter_parts = inline_interpreter_parts(parts);
    if !matches!(
        shell_command_name(interpreter_parts.first()?),
        "python" | "python3"
    ) {
        return None;
    }
    let script_index = interpreter_parts.iter().position(|part| part == "-c")? + 1;
    interpreter_parts.get(script_index).cloned()
}

fn identifier(name: Option<&Identifier>) -> Option<&str> {
    name.map(Identifier::as_str)
}

/// `_binding_counts`: every site that binds a name other than through imports.
fn binding_counts<'a>(walked: &[Walked<'a>]) -> Counts<'a> {
    let mut names = Counts::new();
    for entry in walked {
        let name = match entry.node {
            Node::Expr(Expr::Name(name)) if name.ctx.is_store() => Some(name.id.as_str()),
            Node::Stmt(Stmt::FunctionDef(function)) => Some(function.name.as_str()),
            Node::Stmt(Stmt::ClassDef(class)) => Some(class.name.as_str()),
            Node::TypeParam(TypeParam::TypeVar(param)) => Some(param.name.as_str()),
            Node::TypeParam(TypeParam::ParamSpec(param)) => Some(param.name.as_str()),
            Node::TypeParam(TypeParam::TypeVarTuple(param)) => Some(param.name.as_str()),
            Node::Arg(parameter) => Some(parameter.name.as_str()),
            Node::ExceptHandler(handler) => identifier(handler.name.as_ref()),
            Node::Pattern(Pattern::MatchAs(pattern)) => identifier(pattern.name.as_ref()),
            Node::Pattern(Pattern::MatchStar(pattern)) => identifier(pattern.name.as_ref()),
            Node::Pattern(Pattern::MatchMapping(pattern)) => identifier(pattern.rest.as_ref()),
            _ => None,
        };
        if let Some(name) = name.filter(|name| !name.is_empty()) {
            *names.entry(name).or_default() += 1;
        }
    }
    names
}

/// A Path-valued name used only as a receiver that cannot leak the Path.
fn non_escaping_receiver(walked: &[Walked<'_>], index: usize) -> bool {
    let Some((attribute, attribute_index)) = receiver_of(walked, index) else {
        return false;
    };
    let attr = attribute.attr.as_str();
    PATH_INSPECTION_ATTRIBUTES.contains(&attr)
        || ((FILESYSTEM_MUTATION_METHODS.contains(&attr)
            || PATH_NONESCAPING_METHODS.contains(&attr))
            && callee_of(walked, attribute_index).is_some())
}

/// `_path_value_names`: names bound to `pathlib.Path(...)`, with their literal path when
/// every binding is that same literal assignment and no namespace handle, object state
/// write, private state access or escaping use can change the value.
fn path_value_names(walked: &[Walked<'_>], bindings: &Bindings, counts: &Counts<'_>) -> PathValues {
    let mut names = PathValues::new();
    let mut literal_sites: HashMap<&str, usize> = HashMap::new();
    let mut namespace_escape = false;
    for entry in walked {
        namespace_escape |= match entry.node {
            Node::Expr(Expr::Name(name)) => NAMESPACE_ESCAPE_NAMES.contains(&name.id.as_str()),
            Node::Expr(Expr::Attribute(attribute)) => {
                NAMESPACE_ESCAPE_NAMES.contains(&attribute.attr.as_str())
            }
            Node::Alias(alias) => NAMESPACE_ESCAPE_NAMES.contains(&alias.name.as_str()),
            _ => false,
        };
        let (target, value) = match entry.node {
            Node::Stmt(Stmt::Assign(assign)) if assign.targets.len() == 1 => {
                (&assign.targets[0], Some(&*assign.value))
            }
            Node::Stmt(Stmt::AnnAssign(assign)) => (&*assign.target, assign.value.as_deref()),
            Node::Expr(Expr::Named(named)) => (&*named.target, Some(&*named.value)),
            _ => continue,
        };
        let (Expr::Name(target), Some(Expr::Call(call))) = (target, value) else {
            continue;
        };
        if call_name(call, bindings).as_deref() != Some("pathlib.Path") {
            continue;
        }
        let literal = literal_path_call(call).map(str::to_owned);
        let id = target.id.as_str();
        let value = match names.get(id) {
            Some(existing) if *existing != literal => None,
            _ => literal,
        };
        names.insert(id.to_owned(), value);
        *literal_sites.entry(id).or_default() += 1;
    }
    let state_escape = walked
        .iter()
        .enumerate()
        .any(|(index, entry)| match entry.node {
            Node::Expr(Expr::Attribute(attribute)) => {
                !attribute.ctx.is_load() || attribute.attr.as_str().starts_with('_')
            }
            Node::Expr(Expr::Subscript(subscript)) => !subscript.ctx.is_load(),
            Node::Expr(Expr::Name(name)) => {
                name.ctx.is_load()
                    && names.contains_key(name.id.as_str())
                    && !non_escaping_receiver(walked, index)
            }
            _ => false,
        });
    for (name, value) in &mut names {
        let sites = literal_sites.get(name.as_str()).copied().unwrap_or(0);
        if namespace_escape || state_escape || counts.get(name.as_str()).copied() != Some(sites) {
            *value = None;
        }
    }
    names
}

fn trusted_module(name: &str) -> bool {
    PIPELINE_MODULES.contains(&name)
        || PURE_MODULES.contains(&name)
        || TRUSTED_WRITER_MODULES.contains(&name)
}

/// `_has_trusted_mutation_scope`: whether no surrounding code can change the trusted
/// writers. A source-wide proof, not an execution-order or alias analysis; local
/// callables are opaque here even when the read-only proof admits their names.
fn trusted_mutation_scope(
    walked: &[Walked<'_>],
    local_names: &HashSet<&str>,
    bindings: &Bindings,
    path_values: &PathValues,
    counts: &Counts<'_>,
) -> bool {
    // `with open(...) as fh` handles that nothing else binds stay trusted writers.
    let mut open_handles = HashSet::new();
    for entry in walked {
        let Node::Stmt(Stmt::With(with)) = entry.node else {
            continue;
        };
        if with.is_async {
            continue;
        }
        for item in &with.items {
            if let (Some(Expr::Name(handle)), Expr::Call(call)) =
                (item.optional_vars.as_deref(), &item.context_expr)
                && call_name(call, bindings).as_deref() == Some("open")
                && counts.get(handle.id.as_str()) == Some(&1)
                && !bindings.contains_key(handle.id.as_str())
            {
                open_handles.insert(handle.id.as_str());
            }
        }
    }
    for (index, entry) in walked.iter().enumerate() {
        if is_blocked(entry.node)
            || matches!(
                entry.node,
                Node::Stmt(Stmt::FunctionDef(_)) | Node::Expr(Expr::Lambda(_))
            )
        {
            return false;
        }
        let trusted = match entry.node {
            Node::Stmt(Stmt::Import(import)) => import
                .names
                .iter()
                .all(|alias| trusted_module(alias.name.as_str())),
            Node::Stmt(Stmt::ImportFrom(import)) => {
                import.level == 0
                    && import
                        .module
                        .as_ref()
                        .is_some_and(|module| trusted_module(module.as_str()))
            }
            Node::Expr(Expr::Attribute(attribute)) => {
                // A callee is checked with its call; the walk reaches its arguments.
                callee_of(walked, index).is_some()
                    || (PATH_INSPECTION_ATTRIBUTES.contains(&attribute.attr.as_str())
                        && literal_path(&attribute.value, bindings, path_values).is_some())
                    || safe_node(entry.node, local_names, bindings)
            }
            Node::Expr(Expr::Call(call)) => {
                trusted_call(call, local_names, bindings, path_values, &open_handles)
            }
            Node::Stmt(Stmt::With(with)) => with
                .items
                .iter()
                .all(|item| item.context_expr.is_call_expr()),
            Node::Stmt(Stmt::For(for_loop)) => !for_loop.is_async,
            Node::Comprehension(comprehension) => !comprehension.is_async,
            _ => true,
        };
        if !trusted {
            return false;
        }
    }
    true
}

fn trusted_call(
    call: &ruff_python_ast::ExprCall,
    local_names: &HashSet<&str>,
    bindings: &Bindings,
    path_values: &PathValues,
    open_handles: &HashSet<&str>,
) -> bool {
    if call.arguments.args.iter().any(Expr::is_starred_expr)
        || call
            .arguments
            .keywords
            .iter()
            .any(|keyword| keyword.arg.is_none())
    {
        return false;
    }
    let name = call_name(call, bindings).unwrap_or_default();
    let mut known = mutation_call_targets(call, bindings, path_values).is_some()
        || name == "pathlib.Path"
        || BUILTINS.contains(&name.as_str())
        || STREAM_CALLS.contains(&name.as_str())
        || KNOWN_PARSER_CALLS.contains(&name.as_str())
        || is_pure_module_attribute(Some(&name))
        || (name == "open" && is_read_only_open_call(call, 1, OPEN_READ_MODES))
        || (name == "zipfile.ZipFile" && is_read_only_zipfile_call(call));
    if let Expr::Attribute(function) = &*call.func {
        let receiver = &*function.value;
        let attr = function.attr.as_str();
        known = known
            || ((FILESYSTEM_MUTATION_METHODS.contains(&attr)
                || PATH_NONESCAPING_METHODS.contains(&attr))
                && literal_path(receiver, bindings, path_values).is_some())
            || (METHODS.contains(&attr) && safe_node(Node::Expr(receiver), local_names, bindings))
            || (matches!(attr, "write" | "writelines" | "close")
                && match receiver {
                    Expr::Call(opened) => call_name(opened, bindings).as_deref() == Some("open"),
                    Expr::Name(handle) => open_handles.contains(handle.id.as_str()),
                    _ => false,
                });
    }
    known && safe_callbacks(call, &name, bindings)
}

/// `_proven_python_mutation`: the evidenced mutation or escape in rejected source.
/// Reflection escapes, rebinding and dynamic receivers prove a mutation of unknown scope;
/// literal-targeted filesystem calls prove one whose targets are collected.
fn proven_mutation(
    walked: &[Walked<'_>],
    counts: &Counts<'_>,
    bindings: &Bindings,
    path_values: &PathValues,
) -> Option<PythonMutationEvidence> {
    if counts
        .keys()
        .any(|name| is_reserved(name) || bindings.contains_key(*name))
    {
        return Some(UNKNOWN_SCOPE_MUTATION);
    }
    let mut targets: Vec<String> = Vec::new();
    for (index, entry) in walked.iter().enumerate() {
        let escapes = match entry.node {
            Node::Expr(Expr::Name(name)) => {
                let id = name.id.as_str();
                has_dunder_name(id)
                    || REFLECTION_ESCAPE_NAMES.contains(&id)
                    || (id == "open" && callee_of(walked, index).is_none())
            }
            Node::Expr(Expr::Attribute(attribute)) => attribute_escapes(attribute, bindings),
            Node::Stmt(Stmt::Import(import)) => import.names.iter().any(|alias| {
                // A fresh alias rebinds nothing the analysis trusts; one that shadows a
                // reserved name is rebinding by another route.
                alias.asname.as_ref().is_some_and(|asname| {
                    is_reserved(asname.as_str()) && asname.as_str() != alias.name.as_str()
                })
            }),
            Node::Stmt(Stmt::ImportFrom(import)) => {
                import.names.iter().any(|alias| alias.name.as_str() == "*")
            }
            Node::Expr(Expr::Call(call)) => {
                match mutation_call_targets(call, bindings, path_values) {
                    None => false,
                    Some(call_targets) if call_targets.is_empty() => true,
                    Some(call_targets) => {
                        for target in call_targets {
                            if !targets.contains(&target) {
                                targets.push(target);
                            }
                        }
                        false
                    }
                }
            }
            _ => false,
        };
        if escapes {
            return Some(UNKNOWN_SCOPE_MUTATION);
        }
    }
    if targets.is_empty() {
        return None;
    }
    let local_names: HashSet<&str> = counts
        .keys()
        .copied()
        .chain(bindings.keys().map(String::as_str))
        .collect();
    let trusted = trusted_mutation_scope(walked, &local_names, bindings, path_values, counts);
    Some(PythonMutationEvidence {
        targets: Some(targets),
        unverified: !trusted,
    })
}

fn attribute_escapes(attribute: &ruff_python_ast::ExprAttribute, bindings: &Bindings) -> bool {
    let name = attribute_name(attribute);
    let attr = attribute.attr.as_str();
    if has_dunder_name(name.as_deref().unwrap_or(attr))
        && !(attribute.ctx.is_load() && METADATA_DUNDER_ATTRIBUTES.contains(&attr))
    {
        return true;
    }
    if (REFLECTION_ESCAPE_NAMES.contains(&attr) && !is_pure_module_attribute(name.as_deref()))
        || attr == "modules"
    {
        return true;
    }
    if !attribute.ctx.is_load() {
        let root = name
            .as_deref()
            .unwrap_or("")
            .split('.')
            .next()
            .unwrap_or("");
        if bindings.contains_key(root) || is_reserved(root) {
            return true;
        }
    }
    // Resolve an alias first: `import csv as c; c.io` reaches what `csv.io` does.
    canonical_imported_name(name.as_deref(), bindings)
        .filter(|canonical| !canonical.is_empty())
        .is_some_and(|canonical| {
            let mut parts = canonical.split('.');
            parts
                .next()
                .is_some_and(|root| PURE_MODULES.contains(&root))
                && parts.any(|part| part == "io" || part == "sys")
        })
}

/// `_classify_python_source_evidence`: the verdict on `script` and a mutation's evidence,
/// unverified targets included.
pub(super) fn source_evidence(script: &str) -> (PythonExecution, Option<PythonMutationEvidence>) {
    let Ok(module) = parse_module(script) else {
        return (PythonExecution::Indeterminate, None);
    };
    let walked = walk(Node::Module(module.body()));
    let counts = binding_counts(&walked);
    let Some(bindings) = imported_bindings(&walked) else {
        return (PythonExecution::Mutation, Some(UNKNOWN_SCOPE_MUTATION));
    };
    let path_values = path_value_names(&walked, &bindings, &counts);
    if let Some(mutation) = proven_mutation(&walked, &counts, &bindings, &path_values) {
        return (PythonExecution::Mutation, Some(mutation));
    }
    // `proven_mutation` already refused any rebinding of a reserved or imported name.
    let local_names: HashSet<&str> = counts
        .keys()
        .copied()
        .chain(bindings.keys().map(String::as_str))
        .collect();
    if safe_node(Node::Module(module.body()), &local_names, &bindings) {
        (PythonExecution::ReadOnly, None)
    } else {
        (PythonExecution::Indeterminate, None)
    }
}

/// `_classify_python_pipeline_evidence(parts)`.
pub(super) fn pipeline_evidence(
    parts: &[String],
) -> (PythonExecution, Option<PythonMutationEvidence>) {
    match python_inline_script(parts) {
        Some(script) => source_evidence(&script),
        None => (PythonExecution::Indeterminate, None),
    }
}
