//! Path-scope condition helpers (`condition_helpers_paths.py` and the path readers of
//! `condition_helpers.py`). Facts that need the filesystem come from the checkout seam.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gobby_core::admission::py_strip;
use icu_casemap::CaseMapper;
use regex::Regex;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{AnyNodeRef, ExceptHandler, Expr, Stmt};
use serde_json::{Map, Value as Json};

use super::read_path_patterns::HostEnvironment;
use super::{bind, bind_with, text};
use crate::condition::regex_specs::{MatchMode, PatternCompiler, RegexSpec};
use crate::condition::value::{Dict, Value, truthy};
use crate::condition::{Args, HelperError};
use crate::normalize::path_scope::AGENT_STATE_HOME_DIRS;
use crate::normalize::paths::{join, normpath, pure_path};
use crate::normalize::python_source::{DepthLimit, PythonSourceError, parse_module};
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};

pub(super) mod plan_write;
pub(super) mod task_requirement;
pub(crate) use task_requirement::is_resolved_plan_artifact;

/// `_PROVIDER_TEMP_ROOT`: the per-user macOS temp tree.
const PROVIDER_TEMP_ROOT: &str = "/private/var/folders";

/// `_TMPDIR_OPERAND`: a `$TMPDIR` or `${TMPDIR` operand.
static TMPDIR_OPERAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{?TMPDIR\b").expect("TMPDIR operand pattern compiles"));

/// Facts Python takes from the hub process, never from a delivery's node.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathHost {
    /// `Path.home().resolve()`: the anchor of a `~/` write pattern.
    pub resolved_home: PathBuf,
    /// `_temp_scratchpad_roots()`: `tempfile.gettempdir()`, `/tmp` and `/private/tmp`, each
    /// resolved.
    pub temp_roots: Vec<PathBuf>,
    /// `_is_session_transcript` roots: `claude_config_home() / "projects"` and
    /// `Path.home() / ".claude/projects"`, each as given and as its `os.path.realpath`.
    pub transcript_roots: Vec<String>,
    /// `workspaces_root()`: `<gobby_home>/agents_workspaces`. A workspace helper refuses to
    /// answer without it rather than treat every path as outside the root.
    pub workspaces_root: Option<PathBuf>,
    /// The hub process's environment, for `os.path.expandvars` and `os.path.expanduser`.
    pub environment: HostEnvironment,
    /// `credential_file_access` roots: `get_gobby_home()` and `Path.home() / ".gobby"`, each
    /// as `resolve_tool_path` gives it and as `Path.absolute()`. Empty answers protected.
    pub credential_roots: Vec<PathBuf>,
    /// Project path from the trusted hook context.
    pub plan_project_path: Option<String>,
    /// Singular canonical file path from the trusted hook event data.
    pub plan_canonical_file_path: Option<String>,
    /// Provider-to-user-directory metadata in registry order. It must cover every
    /// provider so an inactive provider's linked directory cannot qualify as temp.
    /// An empty mapping grants no scratch writes.
    pub plan_provider_dirs: Vec<(String, String)>,
    /// The hub's configured OS temp root for plan-mode scratch writes.
    pub plan_temp_root: Option<PathBuf>,
    /// Whose plan files a `{conversation}` in the rule's list names.
    pub plan_conversation: PlanConversation,
}

/// The provider conversation that writes, from the trusted hook context.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PlanConversation {
    /// A terminal, whose hook context does not carry the id: every conversation counts.
    Unchecked,
    /// The provider's own id of this conversation.
    Own(String),
    /// A chat that does not know its id yet: no conversation counts.
    #[default]
    Unknown,
}

/// Python `str.casefold`: Unicode full case folding.
pub fn casefold(text: &str) -> String {
    CaseMapper::new().fold_string(text).into_owned()
}

#[cfg(test)]
#[path = "paths/tests.rs"]
mod tests;

#[path = "paths/workspace.rs"]
mod workspace;
pub use workspace::{FileIdentities, LocalIdentities, agent_workspace_write_violation};

#[path = "paths/workspace_reads.rs"]
mod workspace_reads;
pub use workspace_reads::agent_workspace_read_violation;

/// The variables binding a seat's own workspace folder, its epic folder and its SRT run's
/// Unix-socket root (`agent_workspaces.py`, `reserved_variables.py`).
const WORKSPACE_DIR: &str = "_agent_workspace_dir";
const WORKSPACE_EPIC_DIR: &str = "_agent_workspace_epic_dir";
const SRT_SOCKET_ROOT: &str = "_agent_srt_socket_root";

/// `mapping.get(name)` on a condition dict; any other value reads as absent.
pub(crate) fn field<'v>(mapping: &'v Value, name: &str) -> Option<&'v Value> {
    match mapping {
        Value::Dict(dict) => dict_field(dict, name),
        _ => None,
    }
}

fn dict_field<'v>(dict: &'v Dict, name: &str) -> Option<&'v Value> {
    dict.get(&Value::Str(name.into())).ok().flatten()
}

/// A non-empty string value.
fn nonempty(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::Str(text)) if !text.is_empty() => Some(text),
        _ => None,
    }
}

/// The items of a list or tuple value.
fn sequence(value: Option<&Value>) -> &[Value] {
    match value {
        Some(Value::List(items) | Value::Tuple(items)) => items,
        _ => &[],
    }
}

fn push_unique(paths: &mut Vec<String>, candidate: &str) {
    if !candidate.is_empty() && !paths.iter().any(|path| path == candidate) {
        paths.push(candidate.to_owned());
    }
}

pub(super) fn normalize_path(args: &Args) -> Result<Value, HelperError> {
    let [Value::Str(path)] = bind(args, &["p"])? else {
        return Err(HelperError::Exception);
    };
    Ok(Value::Str(slash_normalize(&path).into()))
}

pub(crate) fn paths_written_this_turn(
    variables: &Map<String, Json>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [paths] = bind(args, &["paths"])?;
    let requested = match &paths {
        Value::Str(path) => normalized_nonempty_paths([path.as_ref()]),
        Value::List(paths) | Value::Tuple(paths) => {
            normalized_nonempty_paths(paths.iter().filter_map(text))
        }
        _ => return Ok(Value::Bool(false)),
    };
    if requested.is_empty() {
        return Ok(Value::Bool(false));
    }
    let written = match variables.get("turn_written_paths") {
        Some(Json::String(path)) => normalized_nonempty_paths([path.as_str()]),
        Some(Json::Array(paths)) => {
            normalized_nonempty_paths(paths.iter().filter_map(Json::as_str))
        }
        _ => return Ok(Value::Bool(false)),
    };
    Ok(Value::Bool(requested.is_subset(&written)))
}

fn normalized_nonempty_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> HashSet<String> {
    paths
        .into_iter()
        .filter(|path| !path.is_empty())
        .map(slash_normalize)
        .collect()
}

fn slash_normalize(path: &str) -> String {
    path.replace('\\', "/")
}

pub(super) fn get_touched_file_paths(args: &Args) -> Result<Value, HelperError> {
    let [tool_input] = bind(args, &["tool_input"])?;
    Ok(Value::List(
        touched_file_paths(&tool_input)
            .into_iter()
            .map(|path| Value::Str(path.into()))
            .collect(),
    ))
}

pub(super) fn is_plan_file(args: &Args) -> Result<Value, HelperError> {
    let [path, _] = bind_with(args, &["file_path", "source"], 1)?;
    if !truthy(&path) {
        return Ok(Value::Bool(false));
    }
    let Value::Str(path) = path else {
        return Err(HelperError::Exception);
    };
    Ok(Value::Bool(is_plan_path(&path)))
}

fn is_plan_path(path: &str) -> bool {
    let normalized = normpath(path);
    normalized.rsplit_once('/').is_some_and(|(dirs, file)| {
        file.ends_with(".md")
            && dirs
                .split('/')
                .any(|dir| dir == ".gobby" || AGENT_STATE_HOME_DIRS.contains(&dir))
    })
}

/// `_event_and_tool_paths`: canonical event paths, then the tool's path fields, then the
/// paths a write-like tool input touches, without duplicates.
pub fn event_and_tool_paths(event_data: &Value, tool_input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    let mut append = |value: Option<&Value>| {
        if let Some(Value::Str(text)) = value {
            push_unique(&mut paths, text);
        }
    };
    append(field(event_data, "canonical_file_path"));
    for path in sequence(field(event_data, "canonical_file_paths")) {
        append(Some(path));
    }
    if let Value::Dict(input) = tool_input {
        for key in ["file_path", "path", "pattern"] {
            append(dict_field(input, key));
        }
        for path in sequence(dict_field(input, "file_paths")) {
            append(Some(path));
        }
    }
    for path in touched_file_paths(tool_input) {
        push_unique(&mut paths, &path);
    }
    paths
}

pub(super) fn touches_path(
    args: &Args,
    matches_path: fn(&str) -> bool,
) -> Result<Value, HelperError> {
    let [event_data, tool_input] = bind(args, &["event_data", "tool_input"])?;
    if truthy(&event_data) && !matches!(event_data, Value::Dict(_)) {
        return Err(HelperError::Exception);
    }
    Ok(Value::Bool(
        event_and_tool_paths(&event_data, &tool_input)
            .iter()
            .any(|path| matches_path(path)),
    ))
}

pub(super) fn is_claude_memory_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let parts: Vec<_> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    parts.windows(2).any(|parts| parts == [".claude", "memory"])
        || parts
            .windows(4)
            .any(|parts| matches!(parts, [".claude", "projects", _, "memory"]))
}

pub(super) fn is_ui_design_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let Some((_, extension)) = normalized.rsplit_once('.') else {
        return false;
    };
    match extension {
        "tsx" | "jsx" | "vue" | "svelte" | "astro" | "css" | "scss" | "html" => true,
        "ts" | "js" | "mjs" | "cjs" => {
            normalized.starts_with("web/") || normalized.contains("/web/")
        }
        _ => false,
    }
}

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

pub(super) fn task_commit_project_path_allowlist_violation(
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

const SOURCE_CODE_EXTENSIONS: &[&str] = &[
    ".py", ".rs", ".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs", ".html", ".css", ".scss", ".sass",
    ".less", ".vue", ".svelte", ".astro", ".go", ".java", ".kt", ".kts", ".scala", ".groovy", ".c",
    ".h", ".cpp", ".hpp", ".cc", ".hh", ".cxx", ".hxx", ".cs", ".fs", ".fsx", ".swift", ".m",
    ".mm", ".rb", ".php", ".phtml", ".pl", ".pm", ".lua", ".r", ".R", ".jl", ".ex", ".exs", ".erl",
    ".hrl", ".hs", ".lhs", ".ml", ".mli", ".sql", ".graphql", ".gql", ".proto", ".thrift", ".sh",
    ".bash", ".zsh", ".fish", ".ps1", ".bat", ".cmd",
];
const SOURCE_CODE_FILENAMES: &[&str] = &[
    "Makefile",
    "makefile",
    "GNUmakefile",
    "Dockerfile",
    "dockerfile",
    "Containerfile",
    "Rakefile",
    "rakefile",
    "meson.build",
    "SConstruct",
    "SConscript",
];

pub(super) fn claimed_task_source_code_write(args: &Args) -> Result<Value, HelperError> {
    let [tool_input, event_data] = bind_with(args, &["tool_input", "event_data"], 1)?;
    let canonical = match field(&event_data, "canonical_file_path") {
        Some(Value::Str(path)) => Some(path.as_ref()),
        _ => None,
    };
    let paths = write_file_paths(&tool_input, canonical);
    Ok(Value::Bool(
        paths.is_empty() || paths.iter().any(|path| is_source_code_path(path)),
    ))
}

fn write_file_paths(tool_input: &Value, canonical: Option<&str>) -> Vec<String> {
    let mut paths = touched_file_paths(tool_input);
    if paths.is_empty()
        && let Some(path) = canonical.map(py_strip).filter(|path| !path.is_empty())
    {
        paths.push(path.to_owned());
    }
    paths
}

fn is_source_code_path(path: &str) -> bool {
    let normalized = normpath(path);
    let basename = normalized.rsplit('/').next().unwrap_or_default();
    // Python splitext skips a run of leading dots when looking for an extension.
    SOURCE_CODE_FILENAMES.contains(&basename)
        || SOURCE_CODE_EXTENSIONS.contains(&py_suffix(basename.trim_start_matches('.')))
}

/// `get_touched_file_paths` (`enforcement/blocking.py`): the paths a write-like input touches.
fn touched_file_paths(tool_input: &Value) -> Vec<String> {
    let strip = |value: Option<&Value>| match value {
        Some(Value::Str(text)) if !py_strip(text).is_empty() => Some(py_strip(text).to_owned()),
        _ => None,
    };
    let changes = match tool_input {
        Value::Dict(input) => {
            let listed: Vec<String> = match dict_field(input, "file_paths") {
                Some(Value::List(items)) => items.iter().filter_map(|i| strip(Some(i))).collect(),
                _ => Vec::new(),
            };
            if !listed.is_empty() {
                return dedupe(listed);
            }
            if let Some(path) = strip(dict_field(input, "file_path")) {
                return vec![path];
            }
            match dict_field(input, "changes") {
                Some(Value::List(changes)) => changes,
                _ => return Vec::new(),
            }
        }
        Value::List(changes) => changes,
        _ => return Vec::new(),
    };
    dedupe(changes.iter().filter_map(change_path).collect())
}

/// `_extract_change_path`: the first non-blank path key of a file-change dict.
fn change_path(change: &Value) -> Option<String> {
    let Value::Dict(change) = change else {
        return None;
    };
    [
        "file_path",
        "path",
        "new_path",
        "newPath",
        "target_path",
        "targetPath",
    ]
    .into_iter()
    .find_map(|key| match dict_field(change, key) {
        Some(Value::Str(text)) if !py_strip(text).is_empty() => Some(py_strip(text).to_owned()),
        _ => None,
    })
}

fn dedupe(paths: Vec<String>) -> Vec<String> {
    let mut unique = Vec::new();
    for path in &paths {
        push_unique(&mut unique, path);
    }
    unique
}

/// `variables.get(name)`; a non-mapping `variables` raises as Python's attribute lookup does.
fn variable<'v>(variables: &'v Value, name: &str) -> Result<Option<&'v Value>, HelperError> {
    match variables {
        Value::Dict(dict) => Ok(dict_field(dict, name)),
        _ => Err(HelperError::Exception),
    }
}

/// `agent_workspace_write_dirs`: the seat's own and epic workspace folders that are bound.
pub fn agent_workspace_write_dirs(variables: &Value) -> Result<Vec<String>, HelperError> {
    let mut dirs = Vec::new();
    for name in [WORKSPACE_DIR, WORKSPACE_EPIC_DIR] {
        if let Some(dir) = nonempty(variable(variables, name)?) {
            dirs.push(dir.to_owned());
        }
    }
    Ok(dirs)
}

/// `temp_write_admitted_dirs`: the workspace folders plus the SRT run's socket root.
pub fn temp_write_admitted_dirs(variables: &Value) -> Result<Vec<String>, HelperError> {
    let mut dirs = agent_workspace_write_dirs(variables)?;
    if let Some(root) = nonempty(variable(variables, SRT_SOCKET_ROOT)?) {
        dirs.push(root.to_owned());
    }
    Ok(dirs)
}

/// A helper failure: a checkout read, kept apart so a helper can choose its own answer for an
/// unavailable node, or any other refusal.
pub(super) enum Fault {
    Read(CheckoutReadError),
    Helper(HelperError),
}

impl From<CheckoutReadError> for Fault {
    fn from(error: CheckoutReadError) -> Self {
        Self::Read(error)
    }
}

impl From<Fault> for HelperError {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Read(CheckoutReadError::Unavailable(_)) => Self::UnavailableReader,
            Fault::Read(CheckoutReadError::NotNodeDelivery) => Self::Seam,
            Fault::Helper(error) => error,
        }
    }
}

/// `_resolve_base_dir`: a node's directory stays lexical; a hub directory is resolved.
fn resolve_base_dir<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    value: Option<&Value>,
    base: Option<&Path>,
) -> Result<Option<PathBuf>, CheckoutReadError> {
    let Some(Value::Str(path)) = value else {
        return Ok(None);
    };
    if py_strip(path).is_empty() {
        return Ok(None);
    }
    if !reads.node_origin() {
        return reads.resolve_tool_path(path, base);
    }
    let joined = if path.starts_with('/') {
        path.to_string()
    } else {
        match base.and_then(Path::to_str) {
            Some(base) => join(base, path),
            None => return Ok(None),
        }
    };
    Ok(Some(PathBuf::from(pure_path(&joined))))
}

/// `current_tool_cwd`: the event's `cwd`, or the tool's own `workdir` or `cwd` from it.
fn current_tool_cwd<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event_data: &Value,
) -> Result<Option<PathBuf>, CheckoutReadError> {
    let base = resolve_base_dir(reads, field(event_data, "cwd"), None)?;
    if let Some(Value::Dict(input)) = field(event_data, "tool_input") {
        for key in ["workdir", "cwd"] {
            if let Some(value @ Value::Str(text)) = dict_field(input, key)
                && !py_strip(text).is_empty()
            {
                return resolve_base_dir(reads, Some(value), base.as_deref());
            }
        }
    }
    Ok(base)
}

/// `current_project_root`: the event's `project_path`, else the root above the tool directory.
fn current_project_root<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event_data: &Value,
) -> Result<Option<PathBuf>, CheckoutReadError> {
    if let Some(root) = resolve_base_dir(reads, field(event_data, "project_path"), None)? {
        return Ok(Some(root));
    }
    match current_tool_cwd(reads, event_data)? {
        Some(cwd) => reads.project_root(&cwd),
        None => Ok(None),
    }
}

/// `current_tool_cwd(data) or current_project_root(data)`: where relative paths resolve.
pub(super) fn tool_base<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event_data: &Value,
) -> Result<Option<PathBuf>, CheckoutReadError> {
    match current_tool_cwd(reads, event_data)? {
        Some(cwd) => Ok(Some(cwd)),
        None => current_project_root(reads, event_data),
    }
}

/// `_resolved_write_paths`: every write path resolved, or none when any one cannot be.
fn resolved_write_paths<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event_data: &Value,
    tool_input: &Value,
) -> Result<Vec<PathBuf>, CheckoutReadError> {
    let base = tool_base(reads, event_data)?;
    let mut resolved = Vec::new();
    for raw in event_and_tool_paths(event_data, tool_input) {
        match reads.resolve_tool_path(&raw, base.as_deref())? {
            Some(path) => resolved.push(path),
            None => return Ok(Vec::new()),
        }
    }
    Ok(resolved)
}

/// `write_paths_within`: every write path lies in one allowed directory, compared by
/// component. A relative directory is project-relative, a string is one directory, and an
/// empty write set is false. An unavailable node cannot prove scope, so it is false too.
pub fn write_paths_within<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event_data: &Value,
    tool_input: &Value,
    dirs: &Value,
) -> Result<bool, HelperError> {
    match paths_within(reads, event_data, tool_input, dirs) {
        Err(Fault::Read(CheckoutReadError::Unavailable(_))) => Ok(false),
        result => result.map_err(HelperError::from),
    }
}

fn paths_within<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event_data: &Value,
    tool_input: &Value,
    dirs: &Value,
) -> Result<bool, Fault> {
    let paths = resolved_write_paths(reads, event_data, tool_input)?;
    if paths.is_empty() {
        return Ok(false);
    }
    let root = current_project_root(reads, event_data)?;
    let raws = match dirs {
        Value::Str(_) => vec![dirs.clone()],
        _ => dirs
            .clone()
            .into_iter_values()
            .map_err(|_| Fault::Helper(HelperError::Exception))?,
    };
    let mut allowed = Vec::new();
    for raw in raws {
        if let Value::Str(raw) = raw
            && let Some(directory) = reads.resolve_tool_path(&raw, root.as_deref())?
        {
            allowed.push(directory);
        }
    }
    Ok(paths
        .iter()
        .all(|path| allowed.iter().any(|directory| path.starts_with(directory))))
}

/// `write_paths_match`: every resolved write path fullmatches `pattern`. A leading `~/`
/// anchors it at the resolved home, a leading `./` at the resolved project root.
pub fn write_paths_match<B: NodeCheckoutBackend, C: PatternCompiler>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    compiler: &mut C,
    event_data: &Value,
    tool_input: &Value,
    pattern: &Value,
) -> Result<bool, HelperError> {
    let Value::Str(pattern) = pattern else {
        return Err(HelperError::Exception);
    };
    let pattern = if pattern.starts_with("~/") {
        format!(
            "{}{}",
            re_escape(&host.resolved_home.to_string_lossy()),
            &pattern[1..]
        )
    } else if pattern.starts_with("./") {
        match current_project_root(reads, event_data).map_err(Fault::from)? {
            Some(root) => format!("{}{}", re_escape(&root.to_string_lossy()), &pattern[1..]),
            None => return Ok(false),
        }
    } else {
        pattern.to_string()
    };
    let paths = resolved_write_paths(reads, event_data, tool_input).map_err(Fault::from)?;
    if paths.is_empty() {
        return Ok(false);
    }
    let spec = RegexSpec {
        field: String::new(),
        pattern,
        mode: MatchMode::FullMatch,
        ignore_case: false,
    };
    let prepared = compiler
        .compile(&spec)
        .map_err(|_| HelperError::Exception)?;
    for path in &paths {
        let subject = path.to_string_lossy();
        let found = compiler
            .group0(&prepared, &subject)
            .map_err(|_| HelperError::Exception)?;
        if found != Some(0..subject.len()) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Python `re.escape`: a backslash before each character `re` gives a meaning.
fn re_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if "()[]{}?*+-|^$\\.&~# \t\n\r\u{b}\u{c}".contains(character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// `_temp_write_targets`: the resolved write targets, or every touched path when the
/// normalizer named no write list.
fn temp_write_targets<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    event_data: &Value,
) -> Result<Vec<PathBuf>, Fault> {
    let raw_paths = match field(event_data, "canonical_write_file_paths") {
        Some(list @ Value::List(_)) => list.clone(),
        _ => match field(event_data, "canonical_file_paths") {
            Some(value) if truthy(value) => value.clone(),
            _ => Value::List(Vec::new()),
        },
    };
    let base = tool_base(reads, event_data)?;
    let raw_paths = raw_paths
        .into_iter_values()
        .map_err(|_| Fault::Helper(HelperError::Exception))?;
    let mut targets = Vec::new();
    for raw in raw_paths {
        if let Value::Str(raw) = raw
            && let Some(path) = reads.resolve_tool_path(&raw, base.as_deref())?
        {
            targets.push(path);
        }
    }
    Ok(targets)
}

/// `temp_scratchpad_write`: one write target in a temp root is enough, and so is an
/// unresolved shell write whose command names `$TMPDIR`.
pub fn temp_scratchpad_write<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    event_data: &Value,
    tool_input: &Value,
) -> Result<bool, HelperError> {
    let targets = temp_write_targets(reads, event_data)?;
    let in_temp = |path: &PathBuf| {
        host.temp_roots.iter().any(|root| path.starts_with(root))
            || path.starts_with(PROVIDER_TEMP_ROOT)
    };
    if targets.iter().any(in_temp) {
        return Ok(true);
    }
    let command = match tool_input {
        Value::Dict(input) => dict_field(input, "command"),
        _ => None,
    };
    Ok(matches!(
        field(event_data, "canonical_repo_mutation_scope_unknown"),
        Some(Value::Bool(true))
    ) && matches!(command, Some(Value::Str(command)) if TMPDIR_OPERAND.is_match(command)))
}

/// `session_transcript_write`: a write whose target is a `.jsonl` under a transcript root.
pub fn session_transcript_write<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    host: &PathHost,
    event_data: &Value,
) -> Result<bool, HelperError> {
    if !matches!(field(event_data, "canonical_tool_kind"), Some(Value::Str(kind)) if &**kind == "write")
    {
        return Ok(false);
    }
    let targets = temp_write_targets(reads, event_data)?;
    Ok(targets.iter().any(|path| is_session_transcript(host, path)))
}

/// `_is_session_transcript`: casefolded, because the volume may fold case; a string prefix
/// test against each root.
fn is_session_transcript(host: &PathHost, path: &Path) -> bool {
    let name = path.file_name().map(|name| name.to_string_lossy());
    if casefold(py_suffix(name.as_deref().unwrap_or(""))) != ".jsonl" {
        return false;
    }
    let target = casefold(&path.to_string_lossy());
    host.transcript_roots
        .iter()
        .any(|root| target.starts_with(&format!("{}/", casefold(root))))
}

/// `PurePath.suffix` in Python 3.14 ignores leading dots and keeps a trailing dot.
fn py_suffix(name: &str) -> &str {
    let basename = name.trim_start_matches('.');
    basename.rfind('.').map_or("", |index| &basename[index..])
}

/// `touches_docker_policy_path`: whether any event or tool path names Docker policy.
pub fn touches_docker_policy_path(event_data: &Value, tool_input: &Value) -> bool {
    event_and_tool_paths(event_data, tool_input)
        .iter()
        .any(|path| is_docker_policy_path(path))
}

/// `_is_docker_policy_path`: a `.docker` component or a Docker, Compose or Bake file name.
fn is_docker_policy_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let parts: Vec<String> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect();
    let Some(filename) = parts.last() else {
        return false;
    };
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| filename.starts_with(prefix));
    let ends = |suffixes: &[&str]| suffixes.iter().any(|suffix| filename.ends_with(suffix));
    parts.iter().any(|part| part == ".docker")
        || filename == "dockerfile"
        || starts(&["dockerfile.", "dockerfile-"])
        || filename.ends_with(".dockerfile")
        || filename == "containerfile"
        || filename == ".dockerignore"
        || (filename.starts_with("docker-bake.") && ends(&[".hcl", ".json"]))
        || (ends(&[".yml", ".yaml"])
            && starts(&["docker-compose", "podman-compose", "compose.", "compose-"]))
}
