//! The read-only proof for inline Python (`_is_safe_python_pipeline_node` and its helpers).
//!
//! A script is read-only when every node is drawn from a closed allowlist: pure stdlib
//! modules, a short builtin set, in-memory methods, `open` in read modes, read-only
//! workbook-inspection APIs, and the standard streams. Python checks a node by recursion;
//! the check is a pure conjunction, so here each pending sub-proof is a work item and no
//! tree depth the parser accepts can exhaust the stack.

use std::borrow::Cow;
use std::collections::HashSet;

use ruff_python_ast::{Expr, ExprCall, Parameters, Stmt};

use super::python_ast::{Node, attribute_name};
use super::python_mutation::{
    Bindings, OPEN_READ_MODES, canonical_imported_name, is_read_only_open_call,
    is_read_only_zipfile_call,
};

pub(super) const PIPELINE_MODULES: &[&str] = &["json", "sys"];
/// Pure stdlib modules: no filesystem, process, network, or string-addressed reflection
/// surface (`operator.attrgetter` is why `operator` is absent). Their attributes are
/// admitted one level deep (`re.compile`), never chained (`csv.io.open`).
pub(super) const PURE_MODULES: &[&str] = &[
    "collections",
    "csv",
    "datetime",
    "decimal",
    "fractions",
    "functools",
    "itertools",
    "math",
    "re",
    "statistics",
    "string",
    "textwrap",
];
pub(super) const BUILTINS: &[&str] = &[
    "abs",
    "all",
    "any",
    "bin",
    "bool",
    "bytes",
    "chr",
    "dict",
    "divmod",
    "enumerate",
    "filter",
    "float",
    "frozenset",
    "hash",
    "hex",
    "int",
    "isinstance",
    "iter",
    "len",
    "list",
    "map",
    "max",
    "min",
    "next",
    "oct",
    "ord",
    "pow",
    "print",
    "range",
    "repr",
    "reversed",
    "round",
    "set",
    "slice",
    "sorted",
    "str",
    "sum",
    "tuple",
    "zip",
    "AttributeError",
    "Exception",
    "IndexError",
    "KeyError",
    "StopIteration",
    "TypeError",
    "UnicodeDecodeError",
    "UnicodeEncodeError",
    "ValueError",
    "ZeroDivisionError",
];
/// In-memory methods on values a read-only pipeline can hold: strings, bytes, containers,
/// regex matches, and read-mode file handles.
pub(super) const METHODS: &[&str] = &[
    "add",
    "append",
    "capitalize",
    "casefold",
    "center",
    "clear",
    "close",
    "copy",
    "count",
    "decode",
    "difference",
    "discard",
    "elements",
    "encode",
    "end",
    "endswith",
    "exists",
    "expandtabs",
    "expanduser",
    "extend",
    "find",
    "findall",
    "finditer",
    "format",
    "fullmatch",
    "get",
    "glob",
    "group",
    "groupdict",
    "groups",
    "index",
    "insert",
    "intersection",
    "isalnum",
    "isalpha",
    "isdecimal",
    "isdigit",
    "home",
    "is_dir",
    "is_file",
    "isdisjoint",
    "islower",
    "isnumeric",
    "isspace",
    "issubset",
    "issuperset",
    "istitle",
    "isupper",
    "iterdir",
    "items",
    "join",
    "keys",
    "ljust",
    "lower",
    "lstrip",
    "match",
    "most_common",
    "namelist",
    "partition",
    "pop",
    "popitem",
    "read",
    "readline",
    "readlines",
    "read_bytes",
    "read_text",
    "relative_to",
    "remove",
    "resolve",
    "removeprefix",
    "removesuffix",
    "replace",
    "reverse",
    "rfind",
    "rindex",
    "rjust",
    "rpartition",
    "rsplit",
    "rstrip",
    "search",
    "setdefault",
    "sort",
    "span",
    "split",
    "splitlines",
    "start",
    "startswith",
    "stat",
    "strip",
    "sub",
    "subn",
    "swapcase",
    "symmetric_difference",
    "title",
    "total",
    "union",
    "update",
    "upper",
    "values",
    "zfill",
];
pub(super) const STREAM_CALLS: &[&str] = &[
    "sys.stdin.buffer.read",
    "sys.stdin.buffer.readline",
    "sys.stdin.buffer.readlines",
    "sys.stdin.read",
    "sys.stdin.readline",
    "sys.stdin.readlines",
    "sys.stderr.flush",
    "sys.stderr.write",
    "sys.stdout.flush",
    "sys.stdout.write",
    "sys.stdout.writelines",
];
const SAFE_ATTRIBUTES: &[&str] = &["sys.stdin", "sys.stdin.buffer", "sys.stderr", "sys.stdout"];
const DIAGNOSTIC_VALUE_ATTRIBUTES: &[&str] = &["tag", "tail", "text"];
const KEY_CALLBACK_BUILTINS: &[&str] = &["max", "min", "sorted"];

/// Names a script may never rebind: a rebinding would let the module and builtin
/// allowances apply to an arbitrary value.
pub(super) fn is_reserved(name: &str) -> bool {
    PIPELINE_MODULES.contains(&name) || PURE_MODULES.contains(&name) || BUILTINS.contains(&name)
}

/// `_PYTHON_PIPELINE_BLOCKED_NODES`: async definitions and `with`, classes, `del`,
/// `global` and `nonlocal`.
pub(super) fn is_blocked(node: Node<'_>) -> bool {
    match node {
        Node::Stmt(Stmt::FunctionDef(function)) => function.is_async,
        Node::Stmt(Stmt::With(with)) => with.is_async,
        Node::Stmt(Stmt::ClassDef(_) | Stmt::Delete(_) | Stmt::Global(_) | Stmt::Nonlocal(_)) => {
            true
        }
        _ => false,
    }
}

pub(super) fn has_dunder_name(name: &str) -> bool {
    name.split('.').any(|part| part.starts_with("__"))
}

/// `module.attr` exactly one level below an admitted pure module.
pub(super) fn is_pure_module_attribute(name: Option<&str>) -> bool {
    name.and_then(|name| name.split_once('.'))
        .is_some_and(|(root, attribute)| {
            PURE_MODULES.contains(&root) && !attribute.is_empty() && !attribute.contains('.')
        })
}

fn argument_names(parameters: Option<&Parameters>) -> impl Iterator<Item = &str> {
    parameters.into_iter().flat_map(|parameters| {
        parameters
            .posonlyargs
            .iter()
            .chain(&parameters.args)
            .chain(&parameters.kwonlyargs)
            .map(|parameter| parameter.parameter.name.as_str())
            .chain(
                parameters
                    .vararg
                    .as_deref()
                    .map(|vararg| vararg.name.as_str()),
            )
            .chain(parameters.kwarg.as_deref().map(|kwarg| kwarg.name.as_str()))
    })
}

/// `_is_safe_python_pipeline_node(node, local_names, imported_bindings)`.
pub(super) fn safe_node<'a>(
    node: Node<'a>,
    local_names: &HashSet<&'a str>,
    bindings: &Bindings,
) -> bool {
    let mut proof = Proof::new(Cow::Borrowed(local_names), bindings);
    proof.push(node, 0);
    proof.holds()
}

/// `_has_safe_python_pipeline_callbacks(node, call_name, frozenset(), imported_bindings)`.
pub(super) fn safe_callbacks(call: &ExprCall, call_name: &str, bindings: &Bindings) -> bool {
    let mut proof = Proof::new(Cow::Owned(HashSet::new()), bindings);
    proof.callbacks(call, call_name, 0) && proof.holds()
}

/// Pending sub-proofs, each a node and the index of the name scope it is checked under.
struct Proof<'a, 'b> {
    bindings: &'b Bindings,
    scopes: Vec<Scope<'a, 'b>>,
    work: Vec<(Node<'a>, usize)>,
}

/// One function scope: the names it binds itself and the scope that encloses it. A name
/// is local when the scope or any enclosing scope binds it, so no scope copies its parent.
struct Scope<'a, 'b> {
    parent: Option<usize>,
    names: Cow<'b, HashSet<&'a str>>,
}

impl<'a, 'b> Proof<'a, 'b> {
    fn new(local_names: Cow<'b, HashSet<&'a str>>, bindings: &'b Bindings) -> Self {
        Self {
            bindings,
            scopes: vec![Scope {
                parent: None,
                names: local_names,
            }],
            work: Vec::new(),
        }
    }

    fn push(&mut self, node: Node<'a>, scope: usize) {
        self.work.push((node, scope));
    }

    fn push_expr(&mut self, expr: &'a Expr, scope: usize) {
        self.push(Node::Expr(expr), scope);
    }

    fn holds(mut self) -> bool {
        while let Some((node, scope)) = self.work.pop() {
            if !self.node(node, scope) {
                return false;
            }
        }
        true
    }

    fn local(&self, scope: usize, name: &str) -> bool {
        let mut current = Some(scope);
        while let Some(index) = current {
            let scope = &self.scopes[index];
            if scope.names.contains(name) {
                return true;
            }
            current = scope.parent;
        }
        false
    }

    fn scope_with(&mut self, scope: usize, parameters: Option<&'a Parameters>) -> usize {
        self.scopes.push(Scope {
            parent: Some(scope),
            names: Cow::Owned(argument_names(parameters).collect()),
        });
        self.scopes.len() - 1
    }

    /// One node's own checks; its sub-proofs are queued.
    fn node(&mut self, node: Node<'a>, scope: usize) -> bool {
        if is_blocked(node) {
            return false;
        }
        match node {
            Node::Stmt(Stmt::Import(import)) => import.names.iter().all(|alias| {
                let name = alias.name.as_str();
                let asname = alias.asname.as_ref().map(|asname| asname.as_str());
                ((PIPELINE_MODULES.contains(&name) || PURE_MODULES.contains(&name))
                    && asname.is_none_or(|asname| asname == name))
                    || (name == "zipfile" && asname.is_none_or(|asname| asname == "zipfile"))
                    || (name == "xml.etree.ElementTree"
                        && asname.is_none_or(|asname| asname == "ET"))
            }),
            Node::Stmt(Stmt::ImportFrom(import)) => {
                let module = import.module.as_ref().map(|module| module.as_str());
                import.level == 0
                    && module.is_some_and(|module| {
                        PIPELINE_MODULES.contains(&module)
                            || PURE_MODULES.contains(&module)
                            || module == "pathlib"
                    })
                    && import.names.iter().all(|alias| {
                        let name = alias.name.as_str();
                        name != "*"
                            && !has_dunder_name(name)
                            && alias
                                .asname
                                .as_ref()
                                .is_none_or(|asname| asname.as_str() == name)
                            && (module != Some("pathlib") || name == "Path")
                    })
            }
            Node::Expr(Expr::Name(name)) => {
                let id = name.id.as_str();
                if has_dunder_name(id) || name.ctx.is_del() {
                    return false;
                }
                if name.ctx.is_store() {
                    return !is_reserved(id);
                }
                self.local(scope, id) || is_reserved(id)
            }
            Node::Expr(Expr::Attribute(attribute)) => {
                if !attribute.ctx.is_load() {
                    return false;
                }
                let name = attribute_name(attribute);
                if has_dunder_name(name.as_deref().unwrap_or(attribute.attr.as_str())) {
                    return false;
                }
                if DIAGNOSTIC_VALUE_ATTRIBUTES.contains(&attribute.attr.as_str()) {
                    self.push_expr(&attribute.value, scope);
                    return true;
                }
                name.is_some_and(|name| {
                    SAFE_ATTRIBUTES.contains(&name.as_str())
                        || is_pure_module_attribute(Some(&name))
                })
            }
            Node::Expr(Expr::Call(call)) => self.call(call, scope),
            Node::Expr(Expr::Lambda(lambda)) => {
                let parameters = lambda.parameters.as_deref();
                let scoped = self.scope_with(scope, parameters);
                self.push(Node::Arguments(parameters), scope);
                self.push_expr(&lambda.body, scoped);
                true
            }
            Node::Stmt(Stmt::FunctionDef(function)) => {
                let scoped = self.scope_with(scope, Some(&function.parameters));
                self.push(Node::Arguments(Some(&function.parameters)), scope);
                for decorator in &function.decorator_list {
                    self.push_expr(&decorator.expression, scope);
                }
                if let Some(returns) = function.returns.as_deref() {
                    self.push_expr(returns, scope);
                }
                for stmt in &function.body {
                    self.push(Node::Stmt(stmt), scoped);
                }
                true
            }
            Node::Comprehension(comprehension) if comprehension.is_async => false,
            Node::Stmt(Stmt::With(with)) => {
                for item in &with.items {
                    let Expr::Call(context) = &item.context_expr else {
                        return false;
                    };
                    if !self.call(context, scope) {
                        return false;
                    }
                    match item.optional_vars.as_deref() {
                        None => {}
                        Some(target @ Expr::Name(_)) => self.push_expr(target, scope),
                        Some(_) => return false,
                    }
                }
                for stmt in &with.body {
                    self.push(Node::Stmt(stmt), scope);
                }
                true
            }
            _ => {
                for child in node.children() {
                    self.push(child, scope);
                }
                true
            }
        }
    }

    /// `_is_safe_python_pipeline_call`.
    fn call(&mut self, call: &'a ExprCall, scope: usize) -> bool {
        let arguments = &call.arguments;
        if arguments.args.iter().any(Expr::is_starred_expr)
            || arguments
                .keywords
                .iter()
                .any(|keyword| keyword.arg.is_none())
        {
            return false;
        }
        let call_name = match &*call.func {
            Expr::Name(name) => {
                let id = name.id.as_str();
                let canonical = canonical_imported_name(Some(id), self.bindings);
                if id == "open" {
                    if !is_read_only_open_call(call, 1, OPEN_READ_MODES) {
                        return false;
                    }
                } else if canonical.as_deref() == Some("pathlib.Path") {
                } else if !BUILTINS.contains(&id) && !self.local(scope, id) {
                    return false;
                }
                id.to_owned()
            }
            Expr::Attribute(func) => {
                let attribute = attribute_name(func);
                let call_name = attribute.clone().unwrap_or_else(|| func.attr.to_string());
                if has_dunder_name(&call_name) {
                    return false;
                }
                let canonical = canonical_imported_name(attribute.as_deref(), self.bindings);
                if STREAM_CALLS.contains(&call_name.as_str())
                    || matches!(call_name.as_str(), "json.dumps" | "json.loads")
                {
                } else if canonical.as_deref() == Some("zipfile.ZipFile") {
                    if !is_read_only_zipfile_call(call) {
                        return false;
                    }
                } else if canonical.as_deref() == Some("xml.etree.ElementTree.fromstring") {
                } else if call_name == "json.load" {
                    // A call source is proven with the arguments below.
                    let source_admitted = match arguments.args.first() {
                        Some(Expr::Attribute(source)) => matches!(
                            attribute_name(source).as_deref(),
                            Some("sys.stdin" | "sys.stdin.buffer")
                        ),
                        Some(Expr::Call(_)) => true,
                        Some(Expr::Name(source)) => self.local(scope, source.id.as_str()),
                        _ => false,
                    };
                    if !source_admitted {
                        return false;
                    }
                } else if is_pure_module_attribute(attribute.as_deref()) {
                } else if METHODS.contains(&func.attr.as_str()) {
                    self.push_expr(&func.value, scope);
                } else {
                    return false;
                }
                call_name
            }
            _ => return false,
        };
        if !self.callbacks(call, &call_name, scope) {
            return false;
        }
        for argument in &arguments.args {
            self.push_expr(argument, scope);
        }
        for keyword in &arguments.keywords {
            self.push_expr(&keyword.value, scope);
        }
        true
    }

    /// `_has_safe_python_pipeline_callbacks`.
    fn callbacks(&mut self, call: &'a ExprCall, call_name: &str, scope: usize) -> bool {
        let args = &call.arguments.args;
        match call_name {
            "filter" | "map" => args
                .first()
                .is_some_and(|callback| self.callable(callback, scope, call_name == "filter")),
            "iter" if args.len() >= 2 => self.callable(&args[0], scope, false),
            name if KEY_CALLBACK_BUILTINS.contains(&name) => {
                call.arguments.keywords.iter().all(|keyword| {
                    keyword.arg.as_ref().is_none_or(|arg| arg.as_str() != "key")
                        || self.callable(&keyword.value, scope, true)
                })
            }
            _ => true,
        }
    }

    /// `_is_safe_python_pipeline_callable`.
    fn callable(&mut self, node: &'a Expr, scope: usize, allow_none: bool) -> bool {
        match node {
            Expr::NoneLiteral(_) if allow_none => true,
            Expr::Name(name) => {
                let id = name.id.as_str();
                BUILTINS.contains(&id) || self.local(scope, id)
            }
            Expr::Lambda(_) => {
                self.push_expr(node, scope);
                true
            }
            _ => false,
        }
    }
}

/// Runs the proof as `safe_node` does and reports the scope entries it held at the end.
/// Scopes are only ever added, so the final count is the peak.
#[cfg(test)]
pub(super) fn safe_node_scope_entries<'a>(
    node: Node<'a>,
    local_names: &HashSet<&'a str>,
    bindings: &Bindings,
) -> (bool, usize) {
    let mut proof = Proof::new(Cow::Borrowed(local_names), bindings);
    proof.push(node, 0);
    let mut holds = true;
    while let Some((node, scope)) = proof.work.pop() {
        if !proof.node(node, scope) {
            holds = false;
            break;
        }
    }
    (holds, proof.scope_entries())
}

#[cfg(test)]
impl Proof<'_, '_> {
    fn scope_entries(&self) -> usize {
        self.scopes.iter().map(|scope| scope.names.len()).sum()
    }
}
