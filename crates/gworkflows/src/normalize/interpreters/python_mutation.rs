//! Which inline-Python calls mutate the filesystem, and the literal paths they name
//! (`_python_mutation_targets.py`).

use std::collections::HashMap;

use ruff_python_ast::{Expr, ExprCall};

use super::python_ast::{Node, Walked, attribute_name, literal_string};
use crate::normalize::pyre::py_isspace;

/// Stable import names mapped to their canonical dotted paths.
pub(super) type Bindings = HashMap<String, String>;
/// Names bound to `pathlib.Path(...)`, with the literal path when every binding agrees.
pub(super) type PathValues = HashMap<String, Option<String>>;

pub(super) const OPEN_READ_MODES: &[&str] = &["r", "rb", "rt", "br", "tr"];
const ARCHIVE_MODULES: &[&str] = &["tarfile", "zipfile"];
const TARFILE_OPEN_CALLS: &[&str] = &["tarfile.open", "tarfile.TarFile", "tarfile.TarFile.open"];
/// `r`, then `r:` (random access) or `r|` (stream) with an optional compression.
const TARFILE_READ_MODES: &[&str] = &[
    "r", "r:", "r:*", "r:gz", "r:bz2", "r:xz", "r:zst", "r|", "r|*", "r|gz", "r|bz2", "r|xz",
    "r|zst",
];
pub(super) const FILESYSTEM_MUTATION_METHODS: &[&str] = &[
    "chmod",
    "lchmod",
    "mkdir",
    "rename",
    "replace",
    "rmdir",
    "touch",
    "unlink",
    "write_bytes",
    "write_text",
];
pub(super) const PROCESS_CALLS: &[&str] = &[
    "asyncio.create_subprocess_exec",
    "asyncio.create_subprocess_shell",
    "os.system",
    "subprocess.call",
    "subprocess.check_call",
    "subprocess.check_output",
    "subprocess.Popen",
    "subprocess.run",
];
const MUTATING_COMMANDS: &[&str] = &[
    "cp", "install", "mkdir", "mv", "patch", "rm", "rmdir", "touch", "truncate",
];
const GIT_MUTATING_SUBCOMMANDS: &[&str] =
    &["add", "apply", "checkout", "commit", "restore", "revert"];

/// Module-level filesystem mutations, each with the positional arguments naming the paths
/// it mutates (a copy's source is only read).
fn mutation_call_target_indexes(call_name: &str) -> Option<&'static [usize]> {
    Some(match call_name {
        "os.chmod" | "os.chown" | "os.makedirs" | "os.mkdir" | "os.remove" | "os.rmdir"
        | "os.truncate" | "os.unlink" | "shutil.rmtree" => &[0],
        "os.rename" | "os.renames" | "os.replace" => &[0, 1],
        "shutil.copy"
        | "shutil.copy2"
        | "shutil.copyfile"
        | "shutil.copytree"
        | "shutil.move"
        | "shutil.unpack_archive" => &[1],
        _ => return None,
    })
}

/// `_imported_bindings`: stable import names, or `None` when one name has two identities.
pub(super) fn imported_bindings(walked: &[Walked<'_>]) -> Option<Bindings> {
    let mut bindings = Bindings::new();
    let mut bind = |bound: &str, canonical: String| match bindings.get(bound) {
        Some(existing) if *existing != canonical => false,
        _ => {
            bindings.insert(bound.to_owned(), canonical);
            true
        }
    };
    for entry in walked {
        let Node::Stmt(stmt) = entry.node else {
            continue;
        };
        match stmt {
            ruff_python_ast::Stmt::Import(import) => {
                for alias in &import.names {
                    let name = alias.name.as_str();
                    let (bound, canonical) = match &alias.asname {
                        Some(asname) => (asname.as_str(), name),
                        None => {
                            let root = name.split_once('.').map_or(name, |(root, _)| root);
                            (root, root)
                        }
                    };
                    if !bind(bound, canonical.to_owned()) {
                        return None;
                    }
                }
            }
            ruff_python_ast::Stmt::ImportFrom(import) => {
                let Some(module) = import.module.as_ref().filter(|module| !module.is_empty())
                else {
                    continue;
                };
                for alias in &import.names {
                    let bound = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
                    let canonical = format!("{}.{}", module.as_str(), alias.name.as_str());
                    if !bind(bound, canonical) {
                        return None;
                    }
                }
            }
            _ => {}
        }
    }
    Some(bindings)
}

/// `_canonical_imported_name`: replace an imported root with its canonical path.
pub(super) fn canonical_imported_name(name: Option<&str>, bindings: &Bindings) -> Option<String> {
    let name = name?;
    let (root, remainder) = match name.split_once('.') {
        Some((root, remainder)) => (root, Some(remainder)),
        None => (name, None),
    };
    Some(match (bindings.get(root), remainder) {
        (None, _) => name.to_owned(),
        (Some(canonical), Some(remainder)) => format!("{canonical}.{remainder}"),
        (Some(canonical), None) => canonical.clone(),
    })
}

/// `_call_name`: the canonical dotted name a call's callee resolves to.
pub(super) fn call_name(call: &ExprCall, bindings: &Bindings) -> Option<String> {
    match &*call.func {
        Expr::Name(name) => canonical_imported_name(Some(name.id.as_str()), bindings),
        Expr::Attribute(attribute) => {
            canonical_imported_name(attribute_name(attribute).as_deref(), bindings)
        }
        _ => None,
    }
}

/// `_literal_path_call`: the literal argument of a single-argument `Path('...')` call.
pub(super) fn literal_path_call(call: &ExprCall) -> Option<&str> {
    match (&*call.arguments.args, &*call.arguments.keywords) {
        ([argument], []) => literal_string(argument),
        _ => None,
    }
}

/// `_literal_path`: a string literal, a literal `Path(...)`, or a name bound to one.
pub(super) fn literal_path(
    node: &Expr,
    bindings: &Bindings,
    path_values: &PathValues,
) -> Option<String> {
    match node {
        Expr::Name(name) => path_values.get(name.id.as_str()).cloned().flatten(),
        Expr::Call(call) if call_name(call, bindings).as_deref() == Some("pathlib.Path") => {
            literal_path_call(call).map(str::to_owned)
        }
        _ => literal_string(node).map(str::to_owned),
    }
}

/// `_literal_path_arguments`: the literal paths at `indexes`; empty when any is not literal.
fn literal_path_arguments(
    call: &ExprCall,
    indexes: &[usize],
    bindings: &Bindings,
    path_values: &PathValues,
) -> Vec<String> {
    indexes
        .iter()
        .map(|&index| {
            call.arguments
                .args
                .get(index)
                .and_then(|argument| literal_path(argument, bindings, path_values))
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// `_mutation_call_targets`: `None` when the call is not a proven mutation; an empty list
/// when it is one whose target is not a string literal, so its scope stays unknown.
pub(super) fn mutation_call_targets(
    call: &ExprCall,
    bindings: &Bindings,
    path_values: &PathValues,
) -> Option<Vec<String>> {
    let name = call_name(call, bindings);
    let name = name.as_deref();
    if let Some(indexes) = mutation_call_target_indexes(name.unwrap_or_default()) {
        return Some(literal_path_arguments(call, indexes, bindings, path_values));
    }
    if let Expr::Attribute(func) = &*call.func {
        let receiver = &*func.value;
        let path_receiver = match receiver {
            Expr::Call(receiver) => {
                call_name(receiver, bindings).as_deref() == Some("pathlib.Path")
            }
            Expr::Name(receiver) => path_values.contains_key(receiver.id.as_str()),
            _ => false,
        };
        let receiver_literal = path_receiver
            .then(|| literal_path(receiver, bindings, path_values))
            .flatten();
        let attr = func.attr.as_str();
        if FILESYSTEM_MUTATION_METHODS.contains(&attr) && (attr != "replace" || path_receiver) {
            let Some(receiver_literal) = receiver_literal else {
                return Some(Vec::new());
            };
            if matches!(attr, "rename" | "replace") {
                let destination = literal_path_arguments(call, &[0], bindings, path_values);
                if destination.is_empty() {
                    return Some(Vec::new());
                }
                return Some([vec![receiver_literal], destination].concat());
            }
            return Some(vec![receiver_literal]);
        }
        if attr == "open" && path_receiver && !is_read_only_open_call(call, 0, OPEN_READ_MODES) {
            // `Path(...).open('w')` writes the receiver; a read mode falls through.
            return Some(receiver_literal.into_iter().collect());
        }
        // `extract` is a common name, so it counts only beside an archive import.
        if attr == "extractall"
            || (attr == "extract"
                && bindings.values().any(|canonical| {
                    let root = canonical
                        .split_once('.')
                        .map_or(canonical.as_str(), |(r, _)| r);
                    ARCHIVE_MODULES.contains(&root)
                }))
        {
            return Some(extraction_destination(call, attr, bindings, path_values));
        }
    }
    if name.is_some_and(|name| TARFILE_OPEN_CALLS.contains(&name)) {
        if is_read_only_open_call(call, 1, TARFILE_READ_MODES) {
            return None;
        }
        return Some(literal_path_arguments(call, &[0], bindings, path_values));
    }
    if name == Some("open") || name.unwrap_or_default().ends_with(".open") {
        if is_read_only_open_call(call, 1, OPEN_READ_MODES) {
            return None;
        }
        if name == Some("open") {
            return Some(literal_path_arguments(call, &[0], bindings, path_values));
        }
        return Some(Vec::new());
    }
    if name == Some("zipfile.ZipFile") && !is_read_only_zipfile_call(call) {
        return Some(literal_path_arguments(call, &[0], bindings, path_values));
    }
    if name.is_some_and(|name| PROCESS_CALLS.contains(&name)) {
        let command = literal_process_command(call);
        if command.is_some_and(|command| MUTATING_COMMANDS.contains(&command)) {
            return Some(Vec::new());
        }
        if command == Some("git") {
            let elements: &[Expr] = match call.arguments.args.first() {
                Some(Expr::List(list)) => &list.elts,
                Some(Expr::Tuple(tuple)) => &tuple.elts,
                _ => &[],
            };
            // `values[1:2]` over the string literals only.
            let subcommand = elements.iter().filter_map(literal_string).nth(1);
            if subcommand.is_some_and(|value| GIT_MUTATING_SUBCOMMANDS.contains(&value)) {
                return Some(Vec::new());
            }
        }
    }
    None
}

/// `_is_read_only_open_call`: the mode is absent or a literal in `modes`. `mode_index` is 1
/// for the builtin (`open(path, mode)`) and 0 for the `Path.open(mode)` method form.
pub(super) fn is_read_only_open_call(call: &ExprCall, mode_index: usize, modes: &[&str]) -> bool {
    let mut mode = call.arguments.args.get(mode_index);
    for keyword in &call.arguments.keywords {
        if keyword
            .arg
            .as_ref()
            .is_some_and(|arg| arg.as_str() == "mode")
        {
            mode = Some(&keyword.value);
        }
    }
    mode.is_none_or(|mode| literal_string(mode).is_some_and(|mode| modes.contains(&mode)))
}

/// `_extraction_destination`: an archive extraction's literal destination, or empty.
/// `extractall(path)` and `extract(member, path)` default to the working directory, which
/// is not a literal target either.
fn extraction_destination(
    call: &ExprCall,
    attr: &str,
    bindings: &Bindings,
    path_values: &PathValues,
) -> Vec<String> {
    let index = usize::from(attr != "extractall");
    let mut destination = call.arguments.args.get(index);
    for keyword in &call.arguments.keywords {
        if keyword
            .arg
            .as_ref()
            .is_some_and(|arg| arg.as_str() == "path")
        {
            destination = Some(&keyword.value);
        }
    }
    destination
        .and_then(|destination| literal_path(destination, bindings, path_values))
        .into_iter()
        .collect()
}

/// `_is_read_only_zipfile_call`: the mode is absent or literal `r`.
pub(super) fn is_read_only_zipfile_call(call: &ExprCall) -> bool {
    let mut mode = call.arguments.args.get(1);
    for keyword in &call.arguments.keywords {
        if keyword
            .arg
            .as_ref()
            .is_some_and(|arg| arg.as_str() == "mode")
        {
            mode = Some(&keyword.value);
        }
    }
    mode.is_none_or(|mode| literal_string(mode) == Some("r"))
}

/// `_literal_process_command`: the program a literal process call runs.
fn literal_process_command(call: &ExprCall) -> Option<&str> {
    match call.arguments.args.first()? {
        Expr::StringLiteral(literal) => literal
            .value
            .to_str()
            .split(py_isspace)
            .find(|word| !word.is_empty()),
        Expr::List(ruff_python_ast::ExprList { elts, .. })
        | Expr::Tuple(ruff_python_ast::ExprTuple { elts, .. }) => {
            let executable = literal_string(elts.first()?)?;
            executable.rsplit('/').next()
        }
        _ => None,
    }
}
