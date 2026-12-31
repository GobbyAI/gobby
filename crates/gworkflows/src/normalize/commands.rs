//! Classify plain shell commands independently of recursive shell execution
//! (`_normalization_base_commands.py`).

mod bindings;
mod files;
pub(crate) mod uv;

pub(crate) use bindings::*;
pub(crate) use files::classify_file_command;

use super::git::apply::ApplyRewriteScope;
use super::git::{
    classify_git_mutation, classify_search_segment, git_command_is_read_only, git_mutation_cwd,
};
use super::interpreter_segments::{
    InlineProgram, InterpreterSource, PythonExecution, python_write_segment,
};
use super::navigation::{Navigation, ReadScope, SourceRead};
use super::operands::{
    curl_output_paths, find_has_mutation_predicate, rg_preprocessor, search_command_paths,
    shell_positional_args_after,
};
use super::patch::classify_patch;
use super::paths::{rebase_shell_paths, unique};
use super::sed::classify_sed_segment;
use super::segments::{Confidence, SegmentKind, ShellSegmentMetadata};
use super::shell::{
    contains_unexpanded_shell_reference, looks_file_like, looks_path_target, shell_positional_args,
};
use super::words::{EnvironmentChange, UnwrapOptions, possible_rtk_git, unwrap};
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

/// npx strips any dash count, globs single-dash shorthands and hands the next word to an
/// unknown bare option, so any option outside these switches can name a package.
const NODE_RUNNER_SAFE_OPTIONS: [&str; 4] = ["--", "-q", "--quiet", "--no-install"];
const XARGS_STDIN_FLAGS: [&str; 4] = ["-0", "--null", "-r", "--no-run-if-empty"];
/// Batching options only regroup stdin into reader invocations; the value is separate or
/// attached.
const XARGS_BATCH_FLAGS: [&str; 10] = [
    "-n",
    "-L",
    "-P",
    "-s",
    "-d",
    "--max-args",
    "--max-lines",
    "--max-procs",
    "--max-chars",
    "--delimiter",
];
const TAIL_VALUE_OPTIONS: [&str; 5] = [
    "-b",
    "-s",
    "--sleep-interval",
    "--pid",
    "--max-unchanged-stats",
];
const NAVIGATION_SEGMENTS: &str = "canonical_code_navigation_segments";
const FORMATTER_MUTATION: &str = "canonical_formatter_mutation";

static PYTHON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Apython(?:\d+(?:\.\d+)*)?\z").expect("python name pattern"));

/// What plain-command classification reads through: the checkout, and the typed inputs
/// of code navigation and interpreter source classification.
pub(crate) struct CommandInputs<'a, 'r, B: NodeCheckoutBackend> {
    pub(crate) reads: &'a mut CheckoutReads<'r, B>,
    pub(crate) navigation: &'a mut dyn Navigation,
    pub(crate) interpreters: &'a mut dyn InterpreterSource,
    /// Literal values of the command's leading bare assignments.
    pub(crate) bindings: &'a BTreeMap<String, String>,
    /// The `git apply` patch-read grant (`apply_rewrite_scope`): Granted only by the Bash
    /// tool layer for one literal `git apply` whose provider runs the rewritten input.
    pub(crate) apply_scope: ApplyRewriteScope,
}

/// Whether a plain-command fixed pattern accepts `subject`; `None` for another id.
#[cfg(feature = "test-support")]
pub(in crate::normalize) fn fixed_regex(id: &str, subject: &str) -> Option<bool> {
    match id {
        "uv_python_executable" => Some(PYTHON.is_match(subject)),
        "uv_quiet_flags" => Some(subject.starts_with('-') && uv::verbosity(subject)),
        _ => bindings::binding_fixed_regex(id, subject),
    }
}

/// `code_navigation.shell_command_name`.
pub(crate) fn shell_command_name(command: &str) -> &str {
    command.rsplit('/').next().unwrap_or(command)
}

fn wrapper_options_end(parts: &[String], mut start: usize, value_options: &[&str]) -> usize {
    while start < parts.len() && parts[start].starts_with('-') {
        let part = parts[start].as_str();
        if part == "--" {
            return start + 1;
        }
        if value_options.contains(&part) {
            start += 2;
            continue;
        }
        if matches!(part, "-m" | "-c")
            || part.split_once('=').map_or(part, |(name, _)| name) == "--call"
        {
            break;
        }
        start += 1;
    }
    start
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExecutionCommand {
    pub(crate) parts: Option<Vec<String>>,
    pub(crate) cwd: Option<String>,
    pub(crate) read_only: bool,
    pub(crate) directory_proven: bool,
}

/// A runner whose options cannot be proven: its argv and working directory stay unproven.
fn unproven_runner(cwd: Option<String>) -> ExecutionCommand {
    ExecutionCommand {
        parts: None,
        cwd,
        read_only: false,
        directory_proven: false,
    }
}

/// Expose package-runner argv and its explicit working directory for normal classification.
pub(crate) fn unwrap_execution_command(parts: &[String], cwd: Option<&str>) -> ExecutionCommand {
    // Implicit runner setup must not require write authority for read-only audits.
    let mut parts = parts.to_vec();
    let mut cwd = cwd.map(str::to_owned);
    let mut read_only = true;
    let mut directory_proven = true;
    while let Some(first) = parts.first() {
        let command = shell_command_name(first);
        let index = if command == "rtk"
            && parts.get(1).is_some_and(|next| {
                matches!(next.as_str(), "uv" | "ruff" | "npx" | "bunx" | "prettier")
            })
        {
            // These RTK routes preserve the runner/formatter argv. Other RTK
            // subcommands (e.g. format, read, recall) have their own semantics.
            1
        } else if command == "uv" || command == "uvx" {
            let uv_command = command == "uv";
            let mut tool_run = !uv_command;
            let value_option = |option: &str| uv::UV_VALUE_OPTIONS.contains(&option);
            let Some(lead) = uv::uv_options(&parts, 1, cwd.clone(), false, &value_option, None)
            else {
                return unproven_runner(cwd);
            };
            cwd = lead.cwd;
            let mut end = lead.end;
            let mut flags = lead.flags;
            if uv_command {
                let word = |index: usize| parts.get(index).map(String::as_str);
                if word(end) == Some("tool") && word(end + 1) == Some("run") {
                    tool_run = true;
                    end += 1;
                } else if word(end) != Some("run") {
                    break;
                }
                let Some(run) = uv::uv_options(&parts, end + 1, cwd.clone(), false, &value_option, None)
                else {
                    return unproven_runner(cwd);
                };
                cwd = run.cwd;
                end = run.end;
                flags.extend(run.flags);
                if !tool_run {
                    // --no-sync implies --frozen. Ordinary uv run may update uv.lock.
                    read_only &= ["--frozen", "--locked", "--no-sync"]
                        .iter()
                        .any(|flag| flags.contains(*flag));
                }
            }
            read_only &= !["-U", "--upgrade", "-P", "--upgrade-package", "--upgrade-group", "--env-file"]
                .iter()
                .chain(uv::UV_PACKAGE_OPTIONS)
                .any(|flag| flags.contains(*flag));
            directory_proven &= !flags.contains("--env-file");
            if tool_run && let Some(tool) = parts.get_mut(end) {
                let name = tool.split_once('@').map_or(tool.as_str(), |(name, _)| name);
                *tool = name.to_owned();
            }
            end
        } else if command == "npx" || command == "bunx" {
            let end = wrapper_options_end(&parts, 1, &["--package", "-p"]);
            read_only &= parts
                .get(1..end.min(parts.len()))
                .unwrap_or_default()
                .iter()
                .all(|option| NODE_RUNNER_SAFE_OPTIONS.contains(&option.as_str()));
            parts = parts.get(end..).unwrap_or_default().to_vec();
            if let Some(first) = parts.first()
                && (first == "-c"
                    || first
                        .split_once('=')
                        .map_or(first.as_str(), |(name, _)| name)
                        == "--call")
            {
                // A shell program string is not an executable argv; submit must fail closed.
                return ExecutionCommand {
                    parts: None,
                    cwd,
                    read_only: false,
                    directory_proven: false,
                };
            }
            if let Some(first) = parts.first()
                && !first.contains('/')
                && !first.starts_with('@')
            {
                let (name, spec) = first.split_once('@').unwrap_or((first, ""));
                // An npm:/file:/git: spec swaps in another package; only a version stays
                // read-only.
                read_only &= !spec.contains(':');
                parts[0] = name.to_owned();
            }
            continue;
        } else if PYTHON.is_match(command) {
            let end = wrapper_options_end(&parts, 1, &["-W", "-X", "--check-hash-based-pycs"]);
            if parts.get(end).map(String::as_str) != Some("-m") {
                break;
            }
            end + 1
        } else {
            break;
        };
        parts = parts.get(index..).unwrap_or_default().to_vec();
    }
    ExecutionCommand {
        parts: Some(parts),
        cwd,
        read_only,
        directory_proven,
    }
}

/// Keep environment and runner effects in the proof before argv is discarded.
pub(crate) fn execution_context_is_read_only(parts: &[String]) -> bool {
    const HARMLESS: [&str; 5] = ["LANG", "LC_ALL", "LC_CTYPE", "NO_COLOR", "FORCE_COLOR"];
    let mut assignments = BTreeSet::new();
    let mut parts = parts.to_vec();
    while !parts.is_empty() {
        let unwrapped = unwrap(&parts, UnwrapOptions::default());
        for change in &unwrapped.environment {
            if let EnvironmentChange::Assign(name, _) = change {
                assignments.insert(name.clone());
            }
        }
        // Only presentation/locale variables have known harmless effects here.
        if assignments
            .iter()
            .any(|name| !HARMLESS.contains(&name.as_str()))
        {
            return false;
        }
        if unwrapped
            .words
            .first()
            .is_some_and(|first| first.contains('='))
        {
            return false; // env also accepts names outside the shell assignment grammar.
        }
        if !possible_rtk_git(&unwrapped.words).is_empty() {
            return false; // `unwrap` resolved every known form; this option is unknown.
        }
        let execution = unwrap_execution_command(&unwrapped.words, None);
        let Some(next) = execution.parts.filter(|_| execution.read_only) else {
            return false;
        };
        if next == parts {
            break;
        }
        parts = next;
    }
    true
}

/// Recognize formatter write modes after execution wrappers are removed.
pub(crate) fn formatter_mutates(parts: &[String]) -> bool {
    let Some(first) = parts.first() else {
        return false;
    };
    let command = shell_command_name(first);
    let mut arguments = &parts[1..];
    let has = |arguments: &[String], options: &[&str]| {
        arguments
            .iter()
            .any(|argument| options.contains(&argument.as_str()))
    };
    match command {
        "ruff" => {
            if let Some(end) = arguments.iter().position(|argument| argument == "--") {
                arguments = &arguments[..end];
            }
            if has(arguments, &["--diff"]) {
                return false;
            }
            (has(arguments, &["format"]) && !has(arguments, &["--check"]))
                || has(arguments, &["--fix", "--fix-only"])
        }
        "black" | "isort" | "rustfmt" => !has(arguments, &["--check", "--check-only", "--diff"]),
        "prettier" => has(arguments, &["--write", "-w"]),
        "cargo" => {
            let index = if parts.get(1).is_some_and(|word| word.starts_with('+')) {
                2
            } else {
                1
            };
            parts.get(index).map(String::as_str) == Some("fmt") && !has(arguments, &["--check"])
        }
        _ => false,
    }
}

fn unique_values(values: impl IntoIterator<Item = Value>) -> Vec<Value> {
    let mut seen = Vec::new();
    for value in values {
        if !seen.contains(&value) {
            seen.push(value);
        }
    }
    seen
}

fn list(value: Option<Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

/// Keep write evidence while withholding execution and stdin scope proof.
pub(crate) fn unresolved_execution_metadata(
    item: &ShellSegmentMetadata,
    cwd: Option<&str>,
    outputs: &[String],
    stdin_arguments: bool,
) -> ShellSegmentMetadata {
    let child_is_read_only = item.proven_read_only();
    // An output-producing wrapper does not mutate its child's read operands.
    let mutation_paths: &[String] = if item.repo_mutation || outputs.is_empty() {
        &item.paths
    } else {
        &[]
    };
    let paths = unique(mutation_paths.iter().chain(outputs).cloned());
    let mut extra = item.extra.clone().unwrap_or_default();
    extra.remove("canonical_tree_write_cwds");
    let mut scope = list(extra.get("canonical_unresolved_execution_paths").cloned());
    scope.extend(list(extra.remove("canonical_tree_write_paths")));
    let own: &[String] = if child_is_read_only { outputs } else { &paths };
    scope.extend(own.iter().cloned().map(Value::String));
    if let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty())
        && !child_is_read_only
    {
        scope.push(Value::String(cwd.to_owned()));
    }
    extra.insert("canonical_unresolved_execution".into(), Value::Bool(true));
    extra.insert(
        "canonical_unresolved_execution_paths".into(),
        Value::Array(unique_values(scope)),
    );
    if stdin_arguments && (item.repo_mutation || !outputs.is_empty()) {
        extra.insert(
            "_canonical_repo_mutation_scope_unknown".into(),
            Value::Bool(true),
        );
    }
    let mut metadata = item.clone();
    if !outputs.is_empty() {
        metadata.kind = SegmentKind::Write;
    }
    metadata.paths = paths;
    metadata.write_paths = unique(item.write_paths.iter().chain(outputs).cloned());
    metadata.repo_mutation = item.repo_mutation || !outputs.is_empty();
    metadata.read_only = Some(false);
    metadata.extra = Some(extra);
    metadata
}

/// The reader xargs runs directly on stdin-supplied files: cat, head, tail or nl.
///
/// These xargs flags only split stdin, substitute file names or skip empty input. None of
/// the readers can write or execute, so any options keep them reads. The flag reports
/// replace mode, where a file name can land in any reader word, so no bound holds.
pub(crate) fn xargs_reader(parts: &[String]) -> Option<(Vec<String>, bool)> {
    let mut index = 1;
    let mut replacement: Option<String> = None;
    while index < parts.len() {
        let flag = parts[index].as_str();
        let head: String = flag.chars().take(2).collect();
        if flag == "-I" {
            replacement = Some(parts.get(index + 1).cloned().unwrap_or_default());
            index += 2;
        } else if flag == "-i" || flag == "--replace" {
            replacement = Some("{}".into());
            index += 1;
        } else if let Some(value) = flag.strip_prefix("--replace=") {
            replacement = Some(value.to_owned());
            index += 1;
        } else if flag.starts_with("-I") || flag.starts_with("-i") {
            replacement = Some(flag.chars().skip(2).collect());
            index += 1;
        } else if XARGS_STDIN_FLAGS.contains(&flag) {
            index += 1;
        } else if XARGS_BATCH_FLAGS.contains(&flag) {
            index += 2;
        } else if XARGS_BATCH_FLAGS.contains(&head.as_str())
            || XARGS_BATCH_FLAGS.contains(&flag.split_once('=').map_or(flag, |(name, _)| name))
        {
            index += 1;
        } else {
            break;
        }
    }
    let reader = parts.get(index..).unwrap_or_default().to_vec();
    let first = reader.first()?;
    if !matches!(first.as_str(), "cat" | "head" | "tail" | "nl") {
        return None;
    }
    // GNU xargs may substitute into the utility name itself.
    if replacement
        .as_ref()
        .is_some_and(|value| first.contains(value.as_str()))
    {
        return None;
    }
    Some((reader, replacement.is_some()))
}

/// Python's `cwd or (str(base_cwd) if base_cwd else None)`.
fn scope_cwd(cwd: Option<&str>, base_cwd: Option<&Path>) -> Option<String> {
    cwd.filter(|cwd| !cwd.is_empty())
        .map(str::to_owned)
        .or_else(|| base_cwd.map(|base| base.to_string_lossy().into_owned()))
}

fn execute(read_only: Option<bool>) -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
    metadata.read_only = read_only;
    metadata
}

fn formatter_mutation() -> ShellSegmentMetadata {
    let mut metadata = execute(None);
    let mut extra = Map::new();
    extra.insert(FORMATTER_MUTATION.into(), Value::Bool(true));
    metadata.extra = Some(extra);
    metadata
}

/// Classify one plain command segment.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors Python's keyword arguments"
)]
pub(crate) fn classify_base_command<B: NodeCheckoutBackend>(
    parts: &[String],
    cwd: Option<&str>,
    shell_stdin: bool,
    base_cwd: Option<&Path>,
    raw_parts: Option<&[String]>,
    preprocessor_read_only: bool,
    inputs: &mut CommandInputs<'_, '_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    let Some(first) = parts.first() else {
        return Ok(execute(None));
    };
    let mut cmd = shell_command_name(first).to_owned();
    if cmd == "for" {
        return Ok(classify_for_loop_header(parts, cwd));
    }
    if cmd == "git" {
        let scope = inputs.apply_scope;
        let mut metadata = match classify_git_mutation(parts, cwd, base_cwd, scope, inputs.reads)? {
            Some(metadata) => metadata,
            None => {
                classify_search_segment(&cmd, parts, cwd, base_cwd, shell_stdin, inputs.navigation)
            }
        };
        if git_command_is_read_only(parts) {
            metadata.read_only = Some(true);
        } else {
            let mut extra = metadata.extra.take().unwrap_or_default();
            extra.insert("canonical_git_mutation".into(), Value::Bool(true));
            // Shell-write attribution snapshots the checkout Git writes, not the shell's cwd.
            if let Some(git_cwd) = git_mutation_cwd(parts, cwd, base_cwd) {
                extra.insert(
                    "canonical_git_mutation_cwds".into(),
                    Value::Array(vec![Value::String(git_cwd)]),
                );
            }
            metadata.extra = Some(extra);
        }
        return Ok(metadata);
    }
    let scope = scope_cwd(cwd, base_cwd);
    if formatter_mutates(parts) {
        return Ok(formatter_mutation());
    }
    let word = |index: usize| parts.get(index).map(String::as_str);
    // Ruff check may fix from project configuration, add noqa, or write a report.
    // Only format's explicit inspection modes prove no writes without that cwd.
    if cmd == "ruff" && word(1) == Some("format") && matches!(word(2), Some("--check" | "--diff")) {
        return Ok(execute(Some(true)));
    }
    if matches!(
        cmd.as_str(),
        "pwd" | "ls" | "wc" | "stat" | "true" | "false" | "echo" | "printf" | "uptime"
    ) {
        return Ok(execute(Some(true)));
    }
    // `date` sets the clock from `-s`, `--set` or a bare operand; only display forms are reads.
    if cmd == "date" && parts.iter().skip(1).all(|part| date_display_word(part)) {
        return Ok(execute(Some(true)));
    }
    // Delegate mode prints file scope and review rules; its only write is ocr's own
    // update-check stamp under its home directory.
    if cmd == "ocr"
        && matches!(word(1), Some("delegate" | "d"))
        && matches!(word(2), Some("preview" | "rule"))
    {
        return Ok(execute(Some(true)));
    }
    if cmd == "pre-commit" {
        let index = wrapper_options_end(parts, 1, &["-c", "--config", "--color"]);
        if word(index) == Some("run") {
            return Ok(formatter_mutation());
        }
    }
    if cmd == "uv"
        && let Some(metadata) = uv::classify_uv(parts, cwd, scope.as_deref(), inputs.reads)
    {
        return Ok(metadata);
    }
    if cmd == "patch" {
        return classify_patch(parts, cwd, base_cwd, inputs.reads);
    }
    let interpreter_parts = inputs.interpreters.inline_interpreter_parts(parts);
    if let Some(interpreter) = interpreter_parts.first() {
        let interpreter = shell_command_name(interpreter);
        let arguments = &interpreter_parts[1..];
        if matches!(interpreter, "python" | "python3") && arguments.iter().any(|word| word == "-c")
        {
            let (classification, mutation) = inputs.interpreters.python_pipeline_evidence(parts);
            return Ok(match classification {
                PythonExecution::ReadOnly => execute(Some(true)),
                PythonExecution::Indeterminate => {
                    let mut metadata = execute(None);
                    metadata.confidence = Confidence::Low;
                    metadata
                }
                PythonExecution::Mutation => python_write_segment(mutation.as_ref(), cwd),
            });
        }
        let has_inline_program = (interpreter == "ruby"
            && arguments.iter().any(|word| word == "-e"))
            || (interpreter == "node"
                && arguments.iter().any(|argument| {
                    matches!(argument.as_str(), "-e" | "--eval") || argument.starts_with("--eval=")
                }));
        if has_inline_program {
            let classification = inputs.interpreters.inline_program(interpreter, arguments);
            if classification == InlineProgram::Mutation {
                let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
                metadata.repo_mutation = true;
                return Ok(metadata);
            }
            let read_only = classification == InlineProgram::ReadOnly;
            let mut metadata = execute(Some(read_only));
            metadata.confidence = if read_only {
                Confidence::High
            } else {
                Confidence::Low
            };
            return Ok(metadata);
        }
    }
    if cmd == "curl" {
        let (writes_file, paths) = curl_output_paths(parts);
        if writes_file {
            let paths = rebase_shell_paths(&paths, cwd);
            let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
            metadata.paths = paths.clone();
            metadata.write_paths = paths;
            metadata.repo_mutation = true;
            return Ok(metadata);
        }
        return Ok(execute(None));
    }
    if cmd == "find" {
        let paths = inputs
            .navigation
            .rebase_paths(&search_command_paths(&cmd, parts), cwd);
        let mutates = find_has_mutation_predicate(parts);
        let mut metadata = execute(Some(!mutates));
        metadata.extra = Some(inputs.navigation.find(parts, &paths));
        metadata.paths = paths;
        metadata.repo_mutation = mutates;
        return Ok(metadata);
    }
    if matches!(cmd.as_str(), "rg" | "grep") {
        let mut search =
            classify_search_segment(&cmd, parts, cwd, base_cwd, shell_stdin, inputs.navigation);
        if cmd == "rg" && rg_preprocessor(parts).is_some() {
            search.read_only = Some(preprocessor_read_only);
            return Ok(unresolved_execution_metadata(&search, scope.as_deref(), &[], false));
        }
        return Ok(search);
    }
    if cmd == "xargs"
        && let Some((reader, replaced)) = xargs_reader(parts)
    {
        // Only direct readers are proven read-only; nested wrappers may write their own
        // outputs. Stdin supplies file operands, not source contents; their scope is unknown.
        let navigation = inputs.navigation.xargs_read(&reader, replaced);
        let mut extra = navigation.clone();
        extra.insert(
            NAVIGATION_SEGMENTS.into(),
            Value::Array(vec![Value::Object(navigation)]),
        );
        let mut metadata = ShellSegmentMetadata::new(SegmentKind::Read);
        metadata.extra = Some(extra);
        return Ok(metadata);
    }
    if cmd == "sudo" || cmd == "xargs" {
        // Privilege/policy changes and stdin-supplied arguments cannot prove a read-only
        // launch.
        if matches!(&parts[1..], [only] if only == "--help" || only == "--version") {
            return Ok(execute(None));
        }
        let fallback = base_cwd.map(|base| base.to_string_lossy().into_owned());
        let scope = cwd
            .filter(|cwd| !cwd.is_empty())
            .map(str::to_owned)
            .or(fallback);
        return Ok(unresolved_execution_metadata(
            &execute(None),
            scope.as_deref(),
            &[],
            false,
        ));
    }
    let awk_parts;
    let mut parts = parts;
    if cmd == "awk" && word(1) == Some("1") {
        // The constant-true program prints every input record.
        awk_parts = std::iter::once("cat".to_owned())
            .chain(parts[2..].iter().cloned())
            .collect::<Vec<_>>();
        parts = &awk_parts;
        cmd = "cat".into();
    }
    if matches!(
        cmd.as_str(),
        "cat" | "head" | "tail" | "bat" | "nl" | "less"
    ) {
        return Ok(classify_source_read(&cmd, parts, cwd, inputs.navigation));
    }
    if cmd == "sed" && parts.len() >= 2 {
        return classify_sed_segment(parts, cwd, raw_parts, base_cwd, inputs);
    }
    classify_file_command(&cmd, parts, cwd, base_cwd, inputs.reads)
}

/// A `date` word that only chooses how the current time prints.
fn date_display_word(word: &str) -> bool {
    matches!(word, "-u" | "--utc" | "--universal" | "-R" | "--rfc-email")
        || word.starts_with('+')
        || word.starts_with("-I")
        || word.starts_with("--iso-8601")
        || word.starts_with("--rfc-3339=")
}

fn classify_source_read(
    cmd: &str,
    parts: &[String],
    cwd: Option<&str>,
    navigation: &mut dyn Navigation,
) -> ShellSegmentMetadata {
    let head_tail = matches!(cmd, "head" | "tail");
    let positional: Vec<String> = if head_tail {
        let mut option_args: BTreeSet<String> =
            navigation.head_tail_value_options().into_iter().collect();
        if cmd == "tail" {
            option_args.extend(TAIL_VALUE_OPTIONS.iter().map(|&option| option.to_owned()));
        }
        // Stdin operands re-read the input stream; the filter bound counts them.
        let stdin_operands = navigation.stdin_operands();
        shell_positional_args_after(parts, 1, "", Some(&option_args), None)
            .into_iter()
            .filter(|operand| !stdin_operands.contains(operand))
            .collect()
    } else {
        shell_positional_args(parts)
            .into_iter()
            .map(str::to_owned)
            .collect()
    };
    let candidates: Vec<String> = positional
        .into_iter()
        .filter(|candidate| {
            looks_file_like(candidate) || contains_unexpanded_shell_reference(candidate)
        })
        .collect();
    let paths = navigation.rebase_paths(&candidates, cwd);
    let (line_count, byte_count) = if head_tail {
        navigation.head_tail_counts(parts)
    } else {
        (None, None)
    };
    let read_scope = if line_count.is_some() {
        ReadScope::LineRange
    } else if byte_count.is_some() {
        ReadScope::ByteRange
    } else {
        ReadScope::FullFile
    };
    let rest = &parts[1..];
    // Interactive less can save output/run a shell; bat can launch an explicit pager or
    // write its configuration/cache instead of reading.
    let bat_writes = cmd == "bat"
        && (rest.first().is_some_and(|word| word == "cache")
            || rest.iter().any(|part| {
                matches!(
                    part.split_once('=').map_or(part.as_str(), |(name, _)| name),
                    "--pager" | "--generate-config"
                )
            }));
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Read);
    metadata.read_only = Some(cmd != "less" && !bat_writes);
    metadata.extra = Some(navigation.source_read(
        &paths,
        SourceRead {
            line_count,
            byte_count,
            read_scope,
            defer_unresolved: true,
        },
    ));
    metadata.paths = paths;
    metadata
}

/// Surface literal iteration paths from a `for <var> in ...` header.
///
/// The loop body arrives as separate segments whose operands are unexpanded variables
/// (dropped as path evidence), so the header's literal list is the only scope signal a
/// `for f in <paths>; do grep ... "$f"` command has.
pub(crate) fn classify_for_loop_header(
    parts: &[String],
    cwd: Option<&str>,
) -> ShellSegmentMetadata {
    let Some(in_index) = parts.iter().position(|part| part == "in") else {
        return execute(None);
    };
    let variable = parts.get(1).map_or("", String::as_str);
    if in_index != 2 || !loop_binding_variable_is_stable(variable) {
        return execute(None);
    }
    // Binding an ordinary scalar runs nothing and writes no file.
    let items = &parts[in_index + 1..];
    if items.is_empty() || items.iter().any(|part| !looks_path_target(part)) {
        return execute(Some(true));
    }
    let mut metadata = execute(Some(true));
    metadata.paths = rebase_shell_paths(items, cwd);
    metadata.loop_binding_variable = Some(variable.to_owned());
    metadata
}
