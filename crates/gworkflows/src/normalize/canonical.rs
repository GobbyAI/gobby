//! Canonical tool metadata inferred from a shell command (`_normalization_canonical.py`).
//!
//! Python's context variables are explicit state on [`Shell`]: the exported Git
//! selector and the unproven shell startup are inherited by nested programs and restored
//! when they return; the script-read budget is granted only at depth 0; the literal
//! bindings `sed` sees start empty in every program.

mod commands;
mod segments;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use self::commands::preserves_directory;
pub(crate) use self::commands::starts_elsewhere;
use super::commands::uv::apply_uv_project_redirect;
use super::commands::{
    CommandInputs, execution_context_is_read_only, literal_assignment_bindings,
    literal_assignment_values, loop_binding_variable_is_stable, raw_shell_word_is_literal,
};
use super::compound::{
    SpannedToken, case_pattern_process_bodies, command_substitution_bodies,
    heredoc_substitution_bodies, process_substitution_bodies, scan_function_program,
    shell_function_bodies,
};
use super::cwd::{ShellDirectoryState, spanned_segments};
use super::env::{UNRESOLVED_DIRECTORY, env_directory_operands, strip_shell_wrappers};
use super::git::apply::ApplyRewriteScope;
use super::git::git_selector_setup;
use super::interpreter_segments::InterpreterSource;
use super::interpreters::classify_stdin_python;
use super::metadata::{
    gate_rewritable_scripts, merge_shell_segment_metadata, unknown_write_metadata,
};
use super::navigation::Navigation;
use super::pipeline::is_read_only_pipeline_stage;
use super::redirects::{
    has_mutating_output_redirection, source_output_destinations, tee_output_channels,
};
use super::segments::{
    SegmentKind, ShellSegment, ShellSegmentMetadata, bound_pipeline_reads,
    mark_pipeline_read_escape, pipeline_filter_output_line_bound, split_shell_segments, truthy,
};
use super::shell::quoted_tilde_word;
use super::shell_execution::ScriptReads;
use super::stdin::shell_stdin_arguments;
use super::{ShellDialect, ShellParseError, ShellScan, ShellToken, scan_shell_command};
use crate::matching::navigation::MAX_NARROW_SOURCE_LINES;
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};

pub(crate) use self::segments::SegmentCall;

/// A failure Python raises rather than degrading to an unknown write.
#[derive(Debug, PartialEq, Eq)]
pub enum ShellError {
    Read(CheckoutReadError),
    Parse(ShellParseError),
}

impl std::fmt::Display for ShellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ShellError {}

impl From<CheckoutReadError> for ShellError {
    fn from(error: CheckoutReadError) -> Self {
        Self::Read(error)
    }
}

impl From<ShellParseError> for ShellError {
    fn from(error: ShellParseError) -> Self {
        Self::Parse(error)
    }
}

/// One `_classify_shell_segment` call, recorded for the conformance corpus.
#[cfg(feature = "test-support")]
#[derive(Debug, Clone)]
pub(crate) struct SegmentTrace {
    pub(crate) parts: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) invocation_cwd: Option<String>,
}

/// The inputs and per-command state of one canonical shell classification.
pub(crate) struct Shell<'a, 'r, B: NodeCheckoutBackend> {
    reads: &'a mut CheckoutReads<'r, B>,
    navigation: &'a mut dyn Navigation,
    interpreters: &'a mut dyn InterpreterSource,
    budget: ScriptReads,
    exported_git_selector: bool,
    startup_unproven: bool,
    sed_bindings: BTreeMap<String, String>,
    /// The Bash tool layer's `git apply` patch-read grant; Denied for every other caller.
    apply_scope: ApplyRewriteScope,
    #[cfg(feature = "test-support")]
    trace: Vec<SegmentTrace>,
}

const SETUP_SEPARATORS: [Option<&str>; 4] = [None, Some("&&"), Some(";"), Some("\n")];

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Python's `sequence[-count:]`.
fn tail<T>(items: &[T], count: usize) -> &[T] {
    &items[items.len().saturating_sub(count)..]
}

fn shell_tokens(tokens: &[SpannedToken]) -> Vec<ShellToken> {
    tokens.iter().map(|spanned| spanned.token.clone()).collect()
}

fn scope_unknown_write() -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.repo_mutation = true;
    metadata.extra = Some(Map::from_iter([(
        "_canonical_repo_mutation_scope_unknown".to_owned(),
        Value::Bool(true),
    )]));
    metadata
}

fn neutral_setup(raw_parts: &[String], source_parts: &[String]) -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
    metadata.neutral_setup = true;
    metadata.shell_words = raw_parts.to_vec();
    metadata.shell_raw_words = source_parts.to_vec();
    metadata
}

/// The scan of a command once its substitutions are masked, with every substitution
/// body and its source position, and the positions of unreadable heredocs.
struct Scanned {
    scan: ShellScan,
    substitutions: Vec<(usize, String)>,
    unresolved_heredocs: BTreeSet<usize>,
}

fn scan_substitutions(
    command: &str,
    initial: Option<ShellScan>,
    depth: usize,
) -> Result<Scanned, ShellParseError> {
    let mut scan = match initial {
        Some(scan) => scan,
        None => scan_shell_command(command, ShellDialect::Bash)?,
    };
    let (masked, mut substitutions) = command_substitution_bodies(command, &scan.spans, depth)?;
    if !substitutions.is_empty() {
        scan = scan_shell_command(&masked, ShellDialect::Bash)?;
    }
    let mut unresolved_heredocs = BTreeSet::new();
    for heredoc in scan.heredocs.iter().filter(|heredoc| !heredoc.quoted) {
        let (bodies, unresolved) = heredoc_substitution_bodies(&heredoc.text, depth);
        let position = scan.spans[heredoc.opener].0;
        substitutions.extend(bodies.into_iter().map(|body| (position, body)));
        if unresolved {
            unresolved_heredocs.insert(position);
        }
    }
    Ok(Scanned {
        scan,
        substitutions,
        unresolved_heredocs,
    })
}

impl<'a, 'r, B: NodeCheckoutBackend> Shell<'a, 'r, B> {
    pub(crate) fn new(
        reads: &'a mut CheckoutReads<'r, B>,
        navigation: &'a mut dyn Navigation,
        interpreters: &'a mut dyn InterpreterSource,
    ) -> Self {
        Self {
            reads,
            navigation,
            interpreters,
            budget: ScriptReads::default(),
            exported_git_selector: false,
            startup_unproven: false,
            sed_bindings: BTreeMap::new(),
            apply_scope: ApplyRewriteScope::Denied,
            #[cfg(feature = "test-support")]
            trace: Vec::new(),
        }
    }

    /// Grant or deny the `git apply` patch read; only the Bash tool layer grants it.
    pub(crate) fn with_apply_scope(mut self, scope: ApplyRewriteScope) -> Self {
        self.apply_scope = scope;
        self
    }

    fn inputs(&mut self) -> CommandInputs<'_, 'r, B> {
        CommandInputs {
            reads: &mut *self.reads,
            navigation: &mut *self.navigation,
            interpreters: &mut *self.interpreters,
            bindings: &self.sed_bindings,
            apply_scope: self.apply_scope,
        }
    }

    /// `_normalize_shell_tool_metadata`: canonical semantics of the visible segments.
    ///
    /// `base_cwd` resolves relative command words only until a segment may change the
    /// shell's directory; after that they fail closed. A top-level call grants the
    /// script-read budget its nested calls share.
    pub(crate) fn normalize(
        &mut self,
        command: &str,
        cwd: Option<&str>,
        depth: usize,
        base_cwd: Option<&Path>,
        pipeline_subshell: bool,
        deferred_functions: bool,
    ) -> Result<Map<String, Value>, ShellError> {
        let selector = self.exported_git_selector;
        let startup = self.startup_unproven;
        if depth == 0 {
            self.exported_git_selector = false;
            self.startup_unproven = false;
        }
        let budget = (depth == 0).then(|| std::mem::take(&mut self.budget));
        // A nested program starts without its caller's assignments.
        let bindings = std::mem::take(&mut self.sed_bindings);
        let result = self.normalize_program(
            command,
            cwd,
            depth,
            base_cwd,
            pipeline_subshell,
            deferred_functions,
        );
        if let Some(budget) = budget {
            self.budget = budget;
        }
        self.exported_git_selector = selector;
        self.startup_unproven = startup;
        self.sed_bindings = bindings;
        result
    }

    fn normalize_program(
        &mut self,
        command: &str,
        cwd: Option<&str>,
        depth: usize,
        base_cwd: Option<&Path>,
        pipeline_subshell: bool,
        deferred_functions: bool,
    ) -> Result<Map<String, Value>, ShellError> {
        let mut command = command.to_owned();
        let mut bodies: BTreeMap<usize, String> = BTreeMap::new();
        let mut unknown = false;
        let mut initial_scan = None;
        if let Ok(scan) = scan_shell_command(&command, ShellDialect::Bash) {
            if scan.tokens.iter().any(|token| {
                token.value.starts_with("BASHOPTS=") || token.value.starts_with("BASH_ENV=")
            }) {
                self.startup_unproven = true;
            }
            match shell_function_bodies(&command, &scan)? {
                Some((program, functions)) => {
                    initial_scan = scan_function_program(&command, &program, &scan);
                    let first = functions.keys().next().copied().unwrap_or_default();
                    unknown = deferred_functions
                        || scan.tokens.iter().zip(&scan.spans).any(|(token, span)| {
                            span.0 > first
                                && matches!(token.value.as_str(), "cd" | "pushd" | "popd" | "eval")
                        });
                    command = program;
                    bodies = functions;
                }
                None => initial_scan = Some(scan),
            }
        }
        let opaque = unknown
            && bodies
                .keys()
                .any(|&start| command.chars().nth(start) != Some('{'));
        let (cwd, base_cwd) = if opaque {
            (Some(UNRESOLVED_DIRECTORY), None)
        } else {
            (cwd, base_cwd)
        };
        let entry = (self.exported_git_selector, self.budget.clone());
        let mut unstable = BTreeSet::new();
        loop {
            let mut directory = ShellDirectoryState::new(cwd.map(str::to_owned));
            directory.unstable_loops.clone_from(&unstable);
            directory.function_bodies.clone_from(&bodies);
            directory.function_scope_unknown = unknown;
            directory.opaque = opaque;
            directory.pipeline_subshell = pipeline_subshell && !self.startup_unproven;
            let result = self.classify_command(
                &command,
                &mut directory,
                depth,
                base_cwd,
                initial_scan.clone(),
            )?;
            if directory.altered_loops.is_subset(&unstable) {
                let texts: Vec<String> = std::iter::once(command.clone())
                    .chain(bodies.values().cloned())
                    .collect();
                return Ok(
                    match apply_uv_project_redirect(Value::Object(result), &texts) {
                        Value::Object(result) => result,
                        _ => Map::new(),
                    },
                );
            }
            unstable.extend(directory.altered_loops.iter().copied());
            self.exported_git_selector = entry.0;
            self.budget = entry.1.clone();
        }
    }

    /// `_classify_shell_command`: classify each segment and merge the results.
    fn classify_command(
        &mut self,
        command: &str,
        directory: &mut ShellDirectoryState,
        depth: usize,
        base_cwd: Option<&Path>,
        initial_scan: Option<ShellScan>,
    ) -> Result<Map<String, Value>, ShellError> {
        let Ok(Scanned {
            scan,
            substitutions,
            unresolved_heredocs,
        }) = scan_substitutions(command, initial_scan, depth)
        else {
            return Ok(unknown_write_metadata());
        };
        if scan.tokens.is_empty() {
            return Ok(Map::new());
        }
        let heredoc_bodies: Vec<String> = scan
            .heredocs
            .iter()
            .filter(|body| body.terminated)
            .map(|body| body.text.clone())
            .collect();
        let segments = split_shell_segments(&scan.tokens);
        let Some(spanned) = spanned_segments(&segments, &scan, command) else {
            return Ok(unknown_write_metadata());
        };
        if directory
            .prepare_groups(&segments, &spanned, Some((command, &scan)))
            .is_err()
        {
            return Ok(unknown_write_metadata());
        }
        // Python indexes raw words by token identity; here by scan position.
        let raw_all: Vec<String> = {
            let text = super::syntax::ShellText::new(command);
            scan.spans
                .iter()
                .map(|&(start, end)| text.slice(start, end).to_owned())
                .collect()
        };
        let positions_by_span: BTreeMap<(usize, usize), usize> = scan
            .spans
            .iter()
            .enumerate()
            .rev()
            .map(|(position, &span)| (span, position))
            .collect();
        let gap_between = |from: usize, to: usize| -> String {
            scan.tokens[from..to]
                .iter()
                .map(|token| token.value.as_str())
                .collect()
        };
        let base_text = base_cwd.map(path_text);
        let mut loop_state = LoopState::default();
        let (mut case_depth, mut pending_case_pattern, mut previous_end) = (0, false, 0);
        let mut compound_directory_change = false;
        // Only the bare assignments that open a command always run in this shell.
        let mut leading_assignments = true;
        let mut literal_values: BTreeMap<String, String> = BTreeMap::new();
        for (index, segment) in segments.iter().enumerate() {
            let consuming_case_pattern = pending_case_pattern;
            let start = segment.positions.first().copied().unwrap_or(previous_end);
            // The scanner has already removed comments and joined line continuations.
            let gap = gap_between(previous_end, start);
            previous_end = segment
                .positions
                .last()
                .map_or(previous_end, |last| last + 1);
            // Case subjects and patterns can execute substitutions before arm syntax is stripped.
            let segment_start = spanned[index].iter().map(|token| token.span.0).min();
            let segment_end = spanned[index].iter().map(|token| token.span.1).max();
            let within = |position: usize| {
                segment_start.is_some_and(|start| start <= position)
                    && segment_end.is_some_and(|end| position < end)
            };
            let (_, mut process_bodies) = process_substitution_bodies(&spanned[index], command)?;
            directory.end_list(segment.separator_before.as_deref());
            let Ok((arm_tokens, depth_after, pending_after)) = directory.compound_tokens(
                spanned[index].clone(),
                &gap,
                case_depth,
                pending_case_pattern,
                command,
            ) else {
                return Ok(unknown_write_metadata());
            };
            (case_depth, pending_case_pattern) = (depth_after, pending_after);
            let (pattern_bodies, unreadable) =
                case_pattern_process_bodies(&spanned[index], &arm_tokens, command)?;
            process_bodies.extend(pattern_bodies);
            if unreadable {
                loop_state.metadata.push(scope_unknown_write());
            }
            let (owner_tokens, _) = process_substitution_bodies(&arm_tokens, command)?;
            let arm_gap = gap.contains(";;") || gap.contains(";&");
            let before = if (consuming_case_pattern && !pending_case_pattern)
                || (case_depth > 0 && arm_gap)
            {
                Some(";")
            } else {
                segment.separator_before.as_deref()
            };
            let next = segments.get(index + 1);
            let mut next_separator = next.and_then(|next| next.separator_before.as_deref());
            if let Some(&next_start) = next
                .filter(|_| case_depth > 0)
                .and_then(|next| next.positions.first())
            {
                let next_gap = gap_between(previous_end, next_start);
                // Next-gap ;& is case fallthrough; a leading & backgrounds this command instead.
                if next_gap.contains(";&") && !next_gap.starts_with('&') {
                    next_separator = Some(";");
                }
            }
            let separates_next = matches!(next_separator, Some("|" | "&"));
            let raw_parts: Vec<String> = owner_tokens
                .iter()
                .map(|token| token.token.value.clone())
                .collect();
            let in_pipeline =
                directory.pipeline_stage(before, next_separator) || next_separator == Some("&");
            let exits = matches!(
                raw_parts.first().map(String::as_str),
                Some("exit" | "return")
            );
            directory.sequence_separator(before, exits && !separates_next);
            let source_parts: Vec<String> =
                owner_tokens.iter().map(|token| token.raw.clone()).collect();
            let substitution_bodies: Vec<&String> = substitutions
                .iter()
                .filter(|(position, _)| within(*position))
                .map(|(_, body)| body)
                .collect();
            let assignment_bindings = (leading_assignments
                && SETUP_SEPARATORS.contains(&before)
                && !separates_next)
                .then(|| {
                    literal_assignment_bindings(&raw_parts, &source_parts, Some(&literal_values))
                })
                .flatten();
            leading_assignments = assignment_bindings.is_some();
            // Leading literal assignments reach only the first command, before anything rebinds them.
            let mut segment_values = BTreeMap::new();
            if assignment_bindings.is_some() {
                let values =
                    literal_assignment_values(&raw_parts, &source_parts, Some(&literal_values))
                        .unwrap_or_default();
                for (name, value) in values {
                    match value {
                        Some(value) if loop_binding_variable_is_stable(&name) => {
                            literal_values.insert(name, value);
                        }
                        _ => {
                            literal_values.remove(&name);
                        }
                    }
                }
            } else {
                let values = std::mem::take(&mut literal_values);
                if SETUP_SEPARATORS.contains(&before) {
                    segment_values = values;
                }
            }
            let parts = strip_shell_wrappers(&raw_parts);
            if git_selector_setup(&raw_parts, &parts) {
                self.exported_git_selector = true;
            }
            let env_directories = env_directory_operands(&raw_parts);
            let segment_cwd =
                directory.invocation_cwd(&raw_parts, &source_parts, base_text.as_deref());
            let mut segment_base = if directory.changed || starts_elsewhere(&parts) {
                None
            } else {
                base_cwd.map(Path::to_path_buf)
            };
            if !env_directories.is_empty() {
                segment_base = segment_cwd
                    .as_deref()
                    .filter(|cwd| !cwd.is_empty())
                    .map(PathBuf::from);
            }
            let body_base = if directory.changed { None } else { base_cwd };
            for body in process_bodies {
                let program = ["sh".to_owned(), "-c".to_owned(), body];
                let metadata = self.without_redirection(
                    &program,
                    directory.cwd.clone().as_deref(),
                    segments::Run::plain(depth, body_base),
                )?;
                loop_state.metadata.push(metadata);
            }
            if unresolved_heredocs.iter().any(|&position| within(position)) {
                loop_state.metadata.push(scope_unknown_write());
            }
            for body in substitution_bodies {
                let program = ["sh".to_owned(), "-c".to_owned(), body.clone()];
                let metadata = self.without_redirection(
                    &program,
                    directory.cwd.clone().as_deref(),
                    segments::Run::plain(depth, body_base),
                )?;
                const UNPROVEN: [&str; 4] = [
                    "canonical_script_execution",
                    "canonical_git_mutation",
                    "canonical_formatter_mutation",
                    "canonical_unresolved_execution",
                ];
                if !metadata.proven_read_only()
                    || UNPROVEN.iter().any(|flag| metadata.extra_flag(flag))
                {
                    loop_state.metadata.push(metadata);
                }
            }
            if parts.first().map(String::as_str) != Some("for") && !preserves_directory(&parts) {
                directory.mark_unproven();
            }
            // Substitution and heredoc metadata precede the owning segment's entry.
            loop_state.positions.push(loop_state.metadata.len());
            // `export` and option-only `set` setup bind like bare assignments, unproven read-only.
            if parts.is_empty() || assignment_bindings.is_some() {
                let mut metadata = neutral_setup(&raw_parts, &source_parts);
                metadata.read_only = (!parts.is_empty()).then_some(false);
                metadata.assignment_bindings = assignment_bindings.unwrap_or_default();
                loop_state.metadata.push(metadata);
                continue;
            }
            let owner_shell_tokens = shell_tokens(&owner_tokens);
            if matches!(parts[0].rsplit('/').next(), Some("cd" | "pushd" | "popd")) {
                compound_directory_change |= directory.compound_pipeline();
                if before == Some("|")
                    && !directory.group_entry
                    && !separates_next
                    && env_directories.is_empty()
                    && !directory.pipeline_subshell
                {
                    directory.invalidate();
                }
                let backgrounded = matches!(before, Some("||" | "&"));
                if env_directories.is_empty()
                    && !in_pipeline
                    && matches!(before, None | Some("&&" | ";" | "\n" | "|" | "||" | "&"))
                    && (!backgrounded || !separates_next)
                {
                    let uncertain = backgrounded
                        || parts
                            .iter()
                            .zip(tail(&source_parts, parts.len()))
                            .any(|(value, raw)| quoted_tilde_word(value, raw));
                    directory.directory_command(&parts, uncertain);
                    directory.list_conditional |= before == Some("&&") || directory.in_conditional;
                }
                let metadata = if has_mutating_output_redirection(&owner_shell_tokens) {
                    // The redirect runs in the invocation directory, before cd changes it.
                    self.classify_segment(
                        owner_tokens.clone(),
                        &parts,
                        segment_cwd.as_deref(),
                        SegmentCall {
                            depth,
                            base_cwd: segment_base.clone(),
                            invocation_cwd: segment_cwd.clone(),
                            ..SegmentCall::default()
                        },
                    )?
                } else {
                    neutral_setup(&raw_parts, &source_parts)
                };
                loop_state.metadata.push(metadata);
                continue;
            }
            let pipeline_filter = before == Some("|")
                && is_read_only_pipeline_stage(
                    &owner_shell_tokens,
                    &parts,
                    Some(tail(&source_parts, parts.len())),
                    segment_cwd.as_deref(),
                    segment_base.as_deref(),
                    &mut self.inputs(),
                )?;
            let final_pipeline_stage =
                next.is_none_or(|next| next.separator_before.as_deref() != Some("|"));
            let output_bound = if pipeline_filter {
                pipeline_filter_output_line_bound(&parts, &mut *self.navigation)
            } else {
                None
            };
            if before == Some("|") {
                let mut channels = BTreeSet::new();
                // A final bounded filter exposes only its limited output, even on stderr.
                if !(final_pipeline_stage
                    && output_bound.is_some_and(|bound| bound <= MAX_NARROW_SOURCE_LINES))
                    && let Some(stdout) =
                        source_output_destinations(&owner_shell_tokens).remove("stdout")
                    && !matches!(stdout.as_str(), "stdout" | "file" | "closed" | "null")
                {
                    channels.insert(stdout);
                }
                if parts[0].rsplit('/').next() == Some("tee") {
                    channels.extend(tee_output_channels(&parts[1..], &shell_tokens(&arm_tokens)));
                }
                if !channels.is_empty() {
                    mark_pipeline_read_escape(
                        &mut loop_state.metadata,
                        &segments,
                        &loop_state.positions,
                        index,
                        &channels,
                    );
                }
            }
            if pipeline_filter {
                let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
                metadata.read_only_pipeline_filter = true;
                metadata.shell_words.clone_from(&raw_parts);
                metadata.shell_raw_words.clone_from(&source_parts);
                loop_state.metadata.push(metadata);
                if final_pipeline_stage {
                    bound_pipeline_reads(
                        &mut loop_state.metadata,
                        &segments,
                        &loop_state.positions,
                        index,
                        output_bound,
                    );
                }
                continue;
            }
            let Some(owner) = owner_segment(segment, &owner_tokens, before, &positions_by_span)
            else {
                return Ok(unknown_write_metadata());
            };
            let mut raw = raw_all.clone();
            for (position, token) in owner.positions.iter().zip(&owner_tokens) {
                raw[*position].clone_from(&token.raw);
            }
            let previous = index.checked_sub(1).map(|prior| &segments[prior]);
            let (stdin_tokens, stdin_parts) = shell_stdin_arguments(&owner, previous, &scan, &raw);
            let stdin_tokens: Vec<SpannedToken> = stdin_tokens
                .into_iter()
                .map(|token| SpannedToken {
                    token: token.token,
                    span: (0, 0),
                    raw: token.raw.unwrap_or_default(),
                })
                .collect();
            let (stdin_tokens, stdin_parts) =
                directory.anchor_program(stdin_tokens, stdin_parts, !in_pipeline && depth == 0);
            let outer_bindings = std::mem::replace(&mut self.sed_bindings, segment_values);
            let classified = self.classify_segment(
                stdin_tokens,
                &stdin_parts,
                directory.redirect_cwd(),
                SegmentCall {
                    depth,
                    piped_stdin: before == Some("|"),
                    base_cwd: segment_base,
                    invocation_cwd: segment_cwd,
                    search_base_cwd: base_cwd.map(Path::to_path_buf),
                },
            );
            self.sed_bindings = outer_bindings;
            let mut metadata = classified?;
            metadata.shell_words.clone_from(&raw_parts);
            metadata.shell_raw_words.clone_from(&source_parts);
            metadata.literal_path_root = base_text.clone().filter(|_| {
                source_parts
                    .iter()
                    .all(|word| raw_shell_word_is_literal(word))
            });
            loop_state.metadata.push(metadata);
            directory.apply_opaque_change(&parts);
        }
        let metadata = classify_stdin_python(loop_state.metadata, &heredoc_bodies)
            .into_iter()
            .map(|mut item| {
                if !execution_context_is_read_only(&item.shell_words) {
                    item.read_only = Some(false);
                }
                item
            })
            .collect();
        let mut result =
            merge_shell_segment_metadata(&gate_rewritable_scripts(metadata), &mut *self.navigation);
        if compound_directory_change && result.get("canonical_repo_mutation").is_some_and(truthy) {
            // Without whole-stage ownership, neither inner nor followup cwd is proven.
            result.insert(
                "canonical_repo_mutation_scope_unknown".into(),
                Value::Bool(true),
            );
        }
        Ok(result)
    }
}

/// The metadata of one command's segments and each segment's own entry index.
#[derive(Default)]
struct LoopState {
    metadata: Vec<ShellSegmentMetadata>,
    positions: Vec<usize>,
}

/// The segment a classified command owns: its arm tokens without process substitutions,
/// each at its scan position. A case-arm token retokenized out of a word that crosses
/// the pattern terminator takes the position of the scan word containing it. `None`
/// when a token lies in no scan word.
fn owner_segment(
    segment: &ShellSegment,
    owner_tokens: &[SpannedToken],
    before: Option<&str>,
    positions_by_span: &BTreeMap<(usize, usize), usize>,
) -> Option<ShellSegment> {
    let (tokens, positions) = owner_tokens
        .iter()
        .map(|token| {
            let (start, end) = token.span;
            positions_by_span
                .get(&token.span)
                .or_else(|| {
                    // Scan words never overlap: the container starts last at or before it.
                    positions_by_span
                        .range(..=(start, usize::MAX))
                        .next_back()
                        .filter(|&(&(_, word_end), _)| end <= word_end)
                        .map(|(_, position)| position)
                })
                .map(|&position| (token.token.clone(), position))
        })
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .unzip();
    Some(ShellSegment {
        tokens,
        positions,
        separator_before: before.map(str::to_owned),
        stderr_pipe: segment.stderr_pipe,
    })
}

/// `cwd_scoped_segments`: the canonical result of `{command, cwd}` and each `touch`
/// segment's depth and directories, read through the hub-local checkout.
#[cfg(feature = "test-support")]
pub fn cwd_scoped_segments(input: &Value) -> Result<Value, String> {
    use crate::matching::navigation::CodeNavigation;
    use crate::seams::LocalCheckout;
    use crate::seams::memory::ScriptedCheckout;
    use gobby_core::hook_ledger::EpochScope;
    use serde_json::json;

    let text = |field: &str| {
        input[field]
            .as_str()
            .ok_or_else(|| format!("{field} needs a string"))
    };
    let (command, cwd) = (text("command")?, text("cwd")?);
    let local = LocalCheckout::default();
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, cwd, &local, &mut backend);
    let mut interpreters = super::interpreters::Interpreters;
    let mut navigation = CodeNavigation;
    let mut shell = Shell::new(&mut reads, &mut navigation, &mut interpreters);
    let metadata = shell
        .normalize(command, Some(cwd), 0, None, false, false)
        .map_err(|error| format!("{error:?}"))?;
    let known = |cwd: &Option<String>| match cwd.as_deref() {
        Some(UNRESOLVED_DIRECTORY) | None => Value::Null,
        Some(cwd) => json!(cwd),
    };
    let segments: Vec<Value> = shell
        .trace
        .iter()
        .filter(|call| call.parts.first().map(String::as_str) == Some("touch"))
        .map(|call| {
            json!({
                "redirect_cwd": known(&call.cwd),
                "invocation_cwd": known(&call.invocation_cwd),
            })
        })
        .collect();
    Ok(json!({
        "write_paths": metadata.get("canonical_write_file_paths").cloned().unwrap_or(Value::Null),
        "scope_unknown": metadata
            .get("_canonical_repo_mutation_scope_unknown")
            .cloned()
            .unwrap_or(Value::Bool(false)),
        "write_segments": segments,
    }))
}
