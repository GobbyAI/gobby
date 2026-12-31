//! One segment's classification (`_normalization_canonical.py:564-999`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::{Shell, ShellError, path_text, tail};
use crate::matching::navigation::metadata::gcode_navigation;
use crate::matching::navigation::recovery::gcode_targets;
use crate::normalize::ShellToken;
use crate::normalize::commands::{
    classify_base_command, shell_command_name, unresolved_execution_metadata,
    unwrap_execution_command, xargs_reader,
};
use crate::normalize::compound::SpannedToken;
use crate::normalize::cwd::{SHELL_WRAPPER_DEPTH, ShellDirectoryState};
use crate::normalize::env::{UNRESOLVED_DIRECTORY, UNRESOLVED_WRAPPER, strip_shell_wrappers};
use crate::normalize::execution::shell_execution;
use crate::normalize::git::{git_command_is_read_only, git_environment_parts};
use crate::normalize::metadata::{dedupe, strings, without_code_index_navigation};
use crate::normalize::operands::rg_preprocessor;
use crate::normalize::path_scope::READ_OPERAND_PATHS;
use crate::normalize::paths::rebase_shell_paths;
use crate::normalize::pipeline::{
    interpreter_reads_program_from_stdin, is_neutral_echo_segment, stdin_program_interpreter,
};
use crate::normalize::redirects::{
    extract_redirection_paths, has_mutating_output_redirection, redirect_source_read_metadata,
};
use crate::normalize::segments::{Confidence, SegmentKind, ShellSegmentMetadata, truthy};
use crate::normalize::shell::{
    has_shell_input_redirection, input_redirection_paths, is_dynamic_program_word,
    kept_after_redirections, quoted_tilde_word,
};
use crate::normalize::shell_execution::{ShellProgram, path_execution};
use crate::normalize::words::{UnwrapOptions, WrapperEffect, possible_rtk_git, unwrap};
use crate::seams::{CheckoutReadError, NodeCheckoutBackend};

/// The keyword arguments of `_classify_shell_segment`.
#[derive(Debug, Clone, Default)]
pub(crate) struct SegmentCall {
    pub(crate) depth: usize,
    pub(crate) piped_stdin: bool,
    pub(crate) base_cwd: Option<PathBuf>,
    pub(crate) invocation_cwd: Option<String>,
    pub(crate) search_base_cwd: Option<PathBuf>,
}

/// The keyword arguments of `_classify_shell_segment_without_redirection`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Run<'p> {
    depth: usize,
    shell_stdin: bool,
    base_cwd: Option<&'p Path>,
    raw_parts: Option<&'p [String]>,
}

impl<'p> Run<'p> {
    pub(super) fn plain(depth: usize, base_cwd: Option<&'p Path>) -> Self {
        Self {
            depth,
            shell_stdin: false,
            base_cwd,
            raw_parts: None,
        }
    }
}

/// Keys a nested program's result carries in its own fields, not its extra.
const NESTED_FIELDS: [&str; 7] = [
    "canonical_tool_kind",
    "canonical_tool_confidence",
    "canonical_repo_mutation",
    "canonical_file_path",
    "canonical_file_paths",
    "canonical_write_file_path",
    "canonical_write_file_paths",
];
const SCRIPT_NAVIGATION: &str = "canonical_code_navigation_script_execution";
const SCOPE_UNKNOWN: &str = "_canonical_repo_mutation_scope_unknown";

fn values(tokens: &[ShellToken]) -> Vec<String> {
    tokens.iter().map(|token| token.value.clone()).collect()
}

/// Python's `a or b` over optional text: an empty string falls through.
fn or_text(first: Option<&str>, second: impl FnOnce() -> Option<String>) -> Option<String> {
    first
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .or_else(second)
}

fn flagged(kind: SegmentKind, extra: &[(&str, Value)]) -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(kind);
    metadata.extra = Some(
        extra
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    );
    metadata
}

fn script_execution() -> ShellSegmentMetadata {
    flagged(
        SegmentKind::Execute,
        &[("canonical_script_execution", Value::Bool(true))],
    )
}

fn stdin_interpreter_write(program: Option<String>, cwd: Option<String>) -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.repo_mutation = true;
    metadata.stdin_program_interpreter = program;
    metadata.cwd = cwd;
    metadata
}

fn mark(value: &mut Value) {
    if let Value::Object(fields) = value {
        fields.insert(SCRIPT_NAVIGATION.into(), Value::Bool(true));
    }
}

/// Script bodies are inspected for mutations without requiring callers to navigate
/// every source file the executed program happens to read.
fn mark_script_navigation(nested: &mut Map<String, Value>) {
    if let Some(Value::Array(segments)) = nested.get_mut("canonical_code_navigation_segments") {
        segments.iter_mut().for_each(mark);
    }
    if let Some(Value::Array(records)) = nested.get_mut("_canonical_pending_source_reads") {
        for record in records {
            if let Some(scope) = record.get_mut("scope") {
                mark(scope);
            }
        }
    }
    if let Some(deferred) = nested.get_mut("_canonical_deferred_source_read")
        && truthy(deferred)
    {
        mark(deferred);
    }
}

fn nested_metadata(nested: Map<String, Value>) -> ShellSegmentMetadata {
    let text = |key: &str| nested.get(key).and_then(Value::as_str);
    let mut metadata = ShellSegmentMetadata::new(
        text("canonical_tool_kind")
            .and_then(SegmentKind::parse)
            .unwrap_or(SegmentKind::Execute),
    );
    metadata.read_only = Some(nested.get("canonical_read_only") == Some(&Value::Bool(true)));
    metadata.paths = strings(nested.get("canonical_file_paths"));
    metadata.write_paths = strings(nested.get("canonical_write_file_paths"));
    metadata.repo_mutation = nested.get("canonical_repo_mutation").is_some_and(truthy);
    metadata.confidence = match text("canonical_tool_confidence") {
        None | Some("high") => Confidence::High,
        Some(_) => Confidence::Low,
    };
    let extra: Map<String, Value> = nested
        .into_iter()
        .filter(|(key, _)| !NESTED_FIELDS.contains(&key.as_str()))
        .collect();
    metadata.extra = (!extra.is_empty()).then_some(extra);
    metadata
}

/// Python's `base + [path for path in more if path not in base]`.
fn append_new(mut base: Vec<String>, more: &[String]) -> Vec<String> {
    let added: Vec<String> = more
        .iter()
        .filter(|path| !base.contains(path))
        .cloned()
        .collect();
    base.extend(added);
    base
}

impl<B: NodeCheckoutBackend> Shell<'_, '_, B> {
    /// `_classify_shell_segment`: classify one segment and keep only the source reads
    /// whose output reaches the caller.
    pub(super) fn classify_segment(
        &mut self,
        tokens: Vec<SpannedToken>,
        parts: &[String],
        cwd: Option<&str>,
        call: SegmentCall,
    ) -> Result<ShellSegmentMetadata, ShellError> {
        #[cfg(feature = "test-support")]
        self.trace.push(super::SegmentTrace {
            parts: parts.to_vec(),
            cwd: cwd.map(str::to_owned),
            invocation_cwd: call.invocation_cwd.clone(),
        });
        let original: Vec<ShellToken> = tokens.iter().map(|token| token.token.clone()).collect();
        let mut metadata = self.segment_impl(tokens, parts, cwd, &call)?;
        let mut extra = redirect_source_read_metadata(metadata.extra.as_ref(), &original);
        if let Some(extra) = extra.as_mut() {
            let paths = strings(extra.get("canonical_tree_write_paths"));
            let effective = or_text(call.invocation_cwd.as_deref(), || {
                or_text(cwd, || {
                    call.search_base_cwd
                        .as_deref()
                        .or(call.base_cwd.as_deref())
                        .map(path_text)
                })
            })
            .filter(|cwd| !cwd.is_empty());
            if !paths.is_empty()
                && let Some(effective) = effective
            {
                let mut contexts = extra
                    .get("canonical_tree_write_cwds")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for path in paths {
                    contexts
                        .entry(path)
                        .or_insert_with(|| Value::Array(vec![Value::from(effective.clone())]));
                }
                extra.insert("canonical_tree_write_cwds".into(), Value::Object(contexts));
            }
        }
        metadata.extra = extra;
        Ok(metadata)
    }

    fn segment_impl(
        &mut self,
        tokens: Vec<SpannedToken>,
        parts: &[String],
        cwd: Option<&str>,
        call: &SegmentCall,
    ) -> Result<ShellSegmentMetadata, ShellError> {
        let mut parts = parts.to_vec();
        let mut raw: Vec<String> = Vec::with_capacity(tokens.len());
        let mut scoped: Vec<ShellToken> = Vec::with_capacity(tokens.len());
        for spanned in tokens {
            let mut token = spanned.token;
            if quoted_tilde_word(&token.value, &spanned.raw) {
                token.value = format!("{UNRESOLVED_DIRECTORY}{}", token.value);
            }
            scoped.push(token);
            raw.push(spanned.raw);
        }
        if !scoped.is_empty() {
            parts = strip_shell_wrappers(&values(&scoped));
        }
        let tokens = scoped;
        let redirection_paths = rebase_shell_paths(&extract_redirection_paths(&tokens), cwd);
        let inputs: Vec<String> = input_redirection_paths(&tokens)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let input_paths = self.navigation.rebase_paths(&inputs, cwd);
        let mut cwd = match &call.invocation_cwd {
            Some(invocation) => Some(invocation.clone()),
            None => cwd.map(str::to_owned),
        };
        let base_cwd = call.base_cwd.as_deref();

        // Classify the base command without redirection operators/targets so a
        // redirect target never masquerades as a positional file argument.
        let plain_kept = kept_after_redirections(&tokens, true);
        let plain_tokens: Vec<ShellToken> =
            plain_kept.iter().map(|&index| tokens[index].clone()).collect();
        let plain_parts = if plain_tokens.len() == tokens.len() {
            parts.clone()
        } else {
            strip_shell_wrappers(&values(&plain_tokens))
        };
        let operand_kept: Vec<usize> = kept_after_redirections(&plain_tokens, false)
            .into_iter()
            .map(|index| plain_kept[index])
            .collect();
        let operand_tokens: Vec<ShellToken> =
            operand_kept.iter().map(|&index| tokens[index].clone()).collect();
        let input_redirected = has_shell_input_redirection(&tokens);
        // An interpreter with no script operand reads its program from stdin whether or
        // not a literal `-` is present, so decide that from parts with every redirection
        // removed: `python3 <<EOF` must classify like `python3 - <<EOF`.
        let mut stdin_parts = if input_redirected {
            strip_shell_wrappers(&values(&operand_tokens))
        } else {
            plain_parts.clone()
        };
        let mut shell_stdin = call.piped_stdin || input_redirected;
        if let Some(first) = plain_tokens.first()
            && !first.quoted
            && let Some(word) = stdin_parts.first()
        {
            // In command position Bash parses `!(...)` as a negated subshell;
            // operand-position extglobs remain ordinary arguments.
            let body = word.strip_prefix("!(").map_or(word.as_str(), |_| &word[1..]);
            if body.len() >= 2
                && body.starts_with('(')
                && body.ends_with(')')
                && !body.starts_with("((")
            {
                stdin_parts = vec!["sh".into(), "-c".into(), body[1..body.len() - 1].to_owned()];
            }
        }
        stdin_parts = git_environment_parts(&values(&tokens), &stdin_parts, self.exported_git_selector);
        let name = stdin_parts
            .first()
            .map(|first| shell_command_name(first).to_owned())
            .unwrap_or_default();
        if name == "rg" && input_paths == ["/dev/null"] {
            shell_stdin = false;
            cwd = or_text(cwd.as_deref(), || {
                Some(
                    call.search_base_cwd
                        .as_deref()
                        .or(base_cwd)
                        .map_or_else(|| ".".to_owned(), path_text),
                )
            });
        }
        if cwd.is_none()
            && (matches!(name.as_str(), "sudo" | "xargs")
                || (name == "rg" && rg_preprocessor(&stdin_parts).is_some()))
        {
            // Script-inspection proof may be lost while the invocation cwd is unchanged.
            cwd = call.search_base_cwd.as_deref().map(path_text);
        }
        let raw_parts: Option<Vec<String>> = (!tokens.is_empty()
            && !stdin_parts.is_empty()
            && operand_tokens.len() >= stdin_parts.len()
            && tail(&values(&operand_tokens), stdin_parts.len()) == stdin_parts.as_slice())
        .then(|| {
            tail(&operand_kept, stdin_parts.len())
                .iter()
                .map(|&index| raw[index].clone())
                .collect()
        });
        let cwd = cwd.as_deref();
        let run = Run {
            depth: call.depth,
            shell_stdin,
            base_cwd,
            raw_parts: raw_parts.as_deref(),
        };

        if let Some((kind, mut extra)) = gcode_navigation(&plain_parts)
            && !(input_redirected || has_mutating_output_redirection(&tokens))
        {
            let command = extra
                .get("canonical_code_index_command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let targets = gcode_targets(&plain_parts, &command);
            let paths = self.navigation.rebase_paths(&targets, cwd);
            for (index, part) in plain_parts.iter().enumerate() {
                if part == "--project" && index + 1 < plain_parts.len() {
                    extra.insert(
                        "canonical_code_index_project".into(),
                        Value::from(plain_parts[index + 1].clone()),
                    );
                } else if let Some(project) = part.strip_prefix("--project=") {
                    extra.insert("canonical_code_index_project".into(), Value::from(project));
                }
            }
            let mut metadata =
                ShellSegmentMetadata::new(SegmentKind::parse(kind).unwrap_or(SegmentKind::Execute));
            metadata.paths = paths;
            metadata.extra = Some(extra);
            metadata.pure_gcode_navigation = true;
            return Ok(metadata);
        }

        if !redirection_paths.is_empty() {
            return self.redirected(&stdin_parts, cwd, run, redirection_paths);
        }

        if !input_paths.is_empty() {
            // Input redirection operands are stdin, never positional arguments.
            let mut base = self.without_redirection(&stdin_parts, cwd, run)?;
            if interpreter_reads_program_from_stdin(&mut *self.interpreters, &stdin_parts) {
                let program = stdin_program_interpreter(&mut *self.interpreters, &stdin_parts);
                base = stdin_interpreter_write(program, cwd.map(str::to_owned));
            }
            // A mutating segment only reads its stdin source, so that path must not
            // widen the mutation scope.
            let input_paths = if base.repo_mutation { Vec::new() } else { input_paths };
            let mut metadata = ShellSegmentMetadata::new(base.kind);
            metadata.paths = append_new(base.paths.clone(), &input_paths);
            metadata.read_only = Some(base.proven_read_only());
            metadata.write_paths = base.write_paths;
            metadata.extra = base.extra;
            metadata.repo_mutation = base.repo_mutation;
            metadata.neutral_setup = base.neutral_setup;
            metadata.pure_gcode_navigation = base.pure_gcode_navigation;
            metadata.read_only_pipeline_filter = base.read_only_pipeline_filter;
            return Ok(metadata);
        }

        if input_redirected {
            if interpreter_reads_program_from_stdin(&mut *self.interpreters, &stdin_parts) {
                let program = stdin_program_interpreter(&mut *self.interpreters, &stdin_parts);
                return Ok(stdin_interpreter_write(program, cwd.map(str::to_owned)));
            }
            // A heredoc only feeds stdin; the command still writes what it names.
            return self.without_redirection(&stdin_parts, cwd, run);
        }

        if is_neutral_echo_segment(&tokens, &plain_parts) {
            let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
            metadata.neutral_setup = true;
            return Ok(metadata);
        }
        self.without_redirection(&stdin_parts, cwd, run)
    }

    /// A segment with output redirections writes its destinations; its base command
    /// keeps only its own mutations as edits.
    fn redirected(
        &mut self,
        stdin_parts: &[String],
        cwd: Option<&str>,
        run: Run<'_>,
        redirection_paths: Vec<String>,
    ) -> Result<ShellSegmentMetadata, ShellError> {
        let base = self.without_redirection(stdin_parts, cwd, run)?;
        let mut extra = without_code_index_navigation(base.extra.as_ref());
        if base.kind == SegmentKind::Write && base.repo_mutation && base.paths.is_empty() {
            // A redirect names its own destination, never the opaque base write's.
            extra.insert(SCOPE_UNKNOWN.into(), Value::Bool(true));
        }
        // Keep read operands for navigation, but attribute only the base command's
        // mutations and the redirect destinations as edits.
        let base_edits = match extra.get("canonical_edit_file_paths") {
            Some(edits) => strings(Some(edits)),
            None if base.repo_mutation => base.paths.clone(),
            None => Vec::new(),
        };
        let edits = dedupe(base_edits.into_iter().chain(redirection_paths.iter().cloned()));
        extra.insert(
            "canonical_edit_file_paths".into(),
            Value::Array(edits.into_iter().map(Value::String).collect()),
        );
        // A shell reads its script as it runs, so output appended to it becomes code.
        for body in strings(extra.get("canonical_script_bodies")) {
            if self.rewrites_script(&redirection_paths, Path::new(&body), cwd, run.base_cwd)? {
                extra.insert("canonical_script_execution".into(), Value::Bool(true));
                break;
            }
        }
        if extra.get("_canonical_patch_input_paths").is_some_and(truthy) {
            extra.insert(SCOPE_UNKNOWN.into(), Value::Bool(true));
        }
        if !base.repo_mutation {
            // Published read operands never widen or obscure the redirect's write scope.
            let reads: Vec<Value> = base
                .paths
                .iter()
                .filter(|path| !redirection_paths.contains(path))
                .cloned()
                .map(Value::String)
                .collect();
            extra.insert(READ_OPERAND_PATHS.into(), Value::Array(reads));
        }
        let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
        metadata.paths = append_new(base.paths.clone(), &redirection_paths);
        metadata.write_paths = append_new(base.write_paths.clone(), &redirection_paths);
        metadata.extra = Some(extra);
        metadata.repo_mutation = true;
        metadata.unverified_write_scope =
            base.unverified_write_scope || (base.repo_mutation && base.paths.is_empty());
        Ok(metadata)
    }

    /// `_rewrites_script`: whether a script body may write its own file, which the
    /// shell is still reading.
    pub(super) fn rewrites_script(
        &mut self,
        paths: &[String],
        script: &Path,
        cwd: Option<&str>,
        base_cwd: Option<&Path>,
    ) -> Result<bool, CheckoutReadError> {
        let base = match cwd {
            None => base_cwd.map(Path::to_path_buf),
            Some(cwd) if Path::new(cwd).is_absolute() => Some(PathBuf::from(cwd)),
            Some(_) => None,
        };
        for path in paths {
            match self.reads.resolve_tool_path(path, base.as_deref())? {
                Some(target) if !script.starts_with(&target) => {}
                _ => return Ok(true),
            }
        }
        Ok(false)
    }

    /// `_classify_shell_segment_without_redirection`.
    pub(super) fn without_redirection(
        &mut self,
        parts: &[String],
        cwd: Option<&str>,
        run: Run<'_>,
    ) -> Result<ShellSegmentMetadata, ShellError> {
        let Some(first) = parts.first() else {
            return Ok(ShellSegmentMetadata::new(SegmentKind::Execute));
        };
        // Known options are gone by now, so this is Git behind an unknown rtk option. Which `git`
        // word starts the call is unproven, so the result restricts and names no file or folder.
        let possible_git = possible_rtk_git(parts);
        if !possible_git.is_empty() {
            let mutates = !possible_git.into_iter().all(git_command_is_read_only);
            let mut metadata = if mutates {
                flagged(
                    SegmentKind::Write,
                    &[
                        (SCOPE_UNKNOWN, Value::Bool(true)),
                        ("canonical_git_mutation", Value::Bool(true)),
                    ],
                )
            } else {
                ShellSegmentMetadata::new(SegmentKind::Execute)
            };
            metadata.repo_mutation = mutates;
            metadata.read_only = Some(false);
            return Ok(metadata);
        }
        let runner = unwrap_execution_command(
            parts,
            or_text(cwd, || run.base_cwd.map(path_text)).as_deref(),
        );
        let mut execution_cwd = runner.cwd;
        let Some(executed) = runner.parts else {
            return Ok(unresolved_execution_metadata(
                &ShellSegmentMetadata::new(SegmentKind::Execute),
                execution_cwd.as_deref(),
                &[],
                false,
            ));
        };
        if executed != parts {
            let execution_raw: Vec<String> = match run.raw_parts {
                Some(raw) if !raw.is_empty() && !executed.is_empty() => {
                    tail(raw, executed.len()).to_vec()
                }
                _ => executed.clone(),
            };
            let execution_cwd = ShellDirectoryState::new(execution_cwd).invocation_cwd(
                &executed,
                &execution_raw,
                run.base_cwd.map(path_text).as_deref(),
            );
            let executed = git_environment_parts(
                &executed,
                &strip_shell_wrappers(&executed),
                self.exported_git_selector,
            );
            let base = match execution_cwd.as_deref().filter(|cwd| !cwd.is_empty()) {
                Some(cwd) => Some(PathBuf::from(cwd)),
                None => run.base_cwd.map(Path::to_path_buf),
            };
            let raw = (!executed.is_empty()).then(|| tail(&execution_raw, executed.len()).to_vec());
            return self.without_redirection(
                &executed,
                execution_cwd.as_deref(),
                Run {
                    base_cwd: base.as_deref(),
                    raw_parts: raw.as_deref(),
                    ..run
                },
            );
        }

        let cmd = shell_command_name(first).to_owned();
        if first == UNRESOLVED_WRAPPER {
            let mut metadata = flagged(SegmentKind::Write, &[(SCOPE_UNKNOWN, Value::Bool(true))]);
            metadata.repo_mutation = true;
            return Ok(metadata);
        }
        let unwrapped = unwrap(parts, UnwrapOptions::default());
        let help = matches!(&parts[1..], [flag] if flag == "--help" || flag == "--version");
        if matches!(cmd.as_str(), "sudo" | "xargs")
            && !help
            && !(cmd == "xargs" && xargs_reader(parts).is_some())
            && run.depth < SHELL_WRAPPER_DEPTH
        {
            let (mut outputs, mut moved, mut stdin) = (Vec::new(), false, false);
            for effect in &unwrapped.effects {
                match effect {
                    WrapperEffect::Cwd(value) => {
                        execution_cwd =
                            rebase_shell_paths(&[value], execution_cwd.as_deref()).pop();
                        moved = true;
                    }
                    WrapperEffect::Output(value) => {
                        outputs.extend(rebase_shell_paths(&[value], execution_cwd.as_deref()));
                    }
                    WrapperEffect::Stdin => stdin = true,
                    WrapperEffect::Environment(_) => {}
                }
            }
            let base = match execution_cwd.as_deref().filter(|cwd| moved && !cwd.is_empty()) {
                Some(cwd) => Some(PathBuf::from(cwd)),
                None => run.base_cwd.map(Path::to_path_buf),
            };
            let inner = self.without_redirection(
                &unwrapped.words,
                execution_cwd.as_deref(),
                Run {
                    depth: run.depth + 1,
                    shell_stdin: run.shell_stdin,
                    base_cwd: base.as_deref(),
                    raw_parts: None,
                },
            )?;
            return Ok(unresolved_execution_metadata(
                &inner,
                execution_cwd.as_deref(),
                &outputs,
                stdin,
            ));
        }
        if unwrapped
            .words
            .first()
            .is_some_and(|word| is_dynamic_program_word(word))
        {
            let mut metadata = script_execution();
            metadata.confidence = Confidence::Low;
            return Ok(metadata);
        }

        let execution = match path_execution(&mut *self.reads, parts, run.base_cwd, self.startup_unproven)? {
            Some(execution) => Some(execution),
            None => shell_execution(parts, run.shell_stdin, self.startup_unproven),
        };
        if let Some(execution) = execution {
            return self.run_program(&cmd, execution, cwd, run);
        }

        let preprocessor = (cmd == "rg").then(|| rg_preprocessor(parts)).flatten();
        let preprocessor_read_only = match preprocessor {
            Some(preprocessor) if run.depth < SHELL_WRAPPER_DEPTH => self
                .without_redirection(
                    &[preprocessor, "$UNRESOLVED".to_owned()],
                    execution_cwd.as_deref(),
                    Run {
                        depth: run.depth + 1,
                        shell_stdin: true,
                        base_cwd: run.base_cwd,
                        raw_parts: None,
                    },
                )?
                .proven_read_only(),
            _ => false,
        };
        Ok(classify_base_command(
            parts,
            cwd,
            run.shell_stdin,
            run.base_cwd,
            run.raw_parts,
            preprocessor_read_only,
            &mut self.inputs(),
        )?)
    }

    /// A shell invocation: classify the program it runs like a nested command.
    fn run_program(
        &mut self,
        cmd: &str,
        execution: crate::normalize::execution::ShellExecution,
        cwd: Option<&str>,
        run: Run<'_>,
    ) -> Result<ShellSegmentMetadata, ShellError> {
        if execution.parse_only {
            // A syntax check reads its script and runs none of it.
            let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
            match &execution.script_word {
                None => metadata.read_only = Some(true),
                Some(word) => {
                    metadata.kind = SegmentKind::Read;
                    metadata.paths = rebase_shell_paths(&[word], cwd);
                }
            }
            return Ok(metadata);
        }
        if matches!(cmd, "source" | ".") {
            // Sourced code can export functions whose later call directory is unknowable.
            let mut metadata = flagged(
                SegmentKind::Write,
                &[
                    ("canonical_script_execution", Value::Bool(true)),
                    (SCOPE_UNKNOWN, Value::Bool(true)),
                ],
            );
            metadata.repo_mutation = true;
            return Ok(metadata);
        }
        let program = self
            .budget
            .program(&mut *self.reads, &execution, run.depth, run.base_cwd)?;
        let (command, script) = match program {
            ShellProgram::Opaque => return Ok(script_execution()),
            ShellProgram::Absent => return Ok(ShellSegmentMetadata::new(SegmentKind::Execute)),
            ShellProgram::Text { command, script } => (command, script),
        };
        let mut nested = self.normalize(
            &command,
            cwd,
            run.depth + 1,
            run.base_cwd,
            execution.pipeline_subshell,
            cmd == "eval",
        )?;
        if let Some(script) = script {
            mark_script_navigation(&mut nested);
            let mut bodies: BTreeSet<String> = strings(nested.get("canonical_script_bodies"))
                .into_iter()
                .collect();
            bodies.insert(path_text(&script));
            nested.insert(
                "canonical_script_bodies".into(),
                Value::Array(bodies.into_iter().map(Value::String).collect()),
            );
            let mut paths = strings(nested.get("canonical_write_file_paths"));
            if nested.get("canonical_repo_mutation").is_some_and(truthy) {
                paths.extend(strings(nested.get("canonical_file_paths")));
            }
            if self.rewrites_script(&paths, &script, cwd, run.base_cwd)? {
                nested.insert("canonical_script_execution".into(), Value::Bool(true));
            }
        }
        Ok(nested_metadata(nested))
    }
}
