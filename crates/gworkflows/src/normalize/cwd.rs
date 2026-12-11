//! Parent-shell directory state across exclusive and fallthrough branches
//! (`_normalization_cwd.py`). Positions are code-point indices. A token's span start
//! stands for Python's token identity: case-arm retokenization keeps source positions.

mod branches;
mod groups;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::commands::raw_shell_word_is_literal;
use super::compound::SpannedToken;
use super::env::{UNRESOLVED_DIRECTORY, env_directory_operands, strip_shell_wrappers};
use super::paths::{join, join_cwd, normpath, pure_path};
use super::segments::{ShellSegment, split_shell_segments};
use super::shell::{
    contains_unexpanded_shell_reference, is_dynamic_program_word, quoted_tilde_word,
};
use super::{ShellDialect, ShellScan, scan_shell_command};

/// Nested `eval` programs past this depth are assumed to change directory.
pub(crate) const SHELL_WRAPPER_DEPTH: usize = 8;

/// The directory stack, or `None` once an unknown operation has lost it.
type Stack = Option<Vec<Option<String>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchKind {
    Case,
    If,
    Loop,
}

#[derive(Debug, Clone)]
struct Branch {
    kind: BranchKind,
    cwd: Option<String>,
    altered: bool,
    in_condition: bool,
    condition_altered: bool,
    loop_id: Option<usize>,
    stack: Stack,
    pipeline: bool,
}

impl Branch {
    fn new(kind: BranchKind, cwd: Option<String>, stack: Stack, pipeline: bool) -> Self {
        Self {
            kind,
            cwd,
            altered: false,
            in_condition: false,
            condition_altered: false,
            loop_id: None,
            stack,
            pipeline,
        }
    }
}

/// A brace group's entry state. Only an isolated group restores it, so only an
/// isolated group takes the enclosing branches.
#[derive(Debug, Clone)]
struct GroupEntry {
    cwd: Option<String>,
    changed: bool,
    branches: Vec<Branch>,
    function: Option<String>,
    isolated: bool,
    list_conditional: bool,
    stack: Stack,
}

/// An and-or list frame: changes before it, changes within it, whether it isolates
/// them, and the enclosing conditional flag.
#[derive(Debug, Clone, Copy)]
struct ListFrame {
    parent: bool,
    within: bool,
    isolated: bool,
    conditional: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ShellDirectoryState {
    pub(crate) cwd: Option<String>,
    pub(crate) pipeline_subshell: bool,
    compound_pipeline_openers: HashSet<usize>,
    compound_pipeline_groups: Vec<bool>,
    stack: Stack,
    pub(crate) changed: bool,
    list_changed: bool,
    pub(crate) list_conditional: bool,
    pub(crate) in_conditional: bool,
    list_frames: Vec<ListFrame>,
    list_ops: Vec<Option<bool>>,
    branches: Vec<Branch>,
    pub(crate) unstable_loops: BTreeSet<usize>,
    pub(crate) altered_loops: BTreeSet<usize>,
    loops_opened: usize,
    group_isolation: HashMap<usize, bool>,
    group_last_pipeline: HashSet<usize>,
    pipeline_group_changes: Vec<Option<bool>>,
    group_functions: HashMap<usize, String>,
    pub(crate) function_bodies: BTreeMap<usize, String>,
    pub(crate) function_scope_unknown: bool,
    pub(crate) opaque: bool,
    function_headers: HashMap<usize, usize>,
    directory_functions: HashSet<String>,
    groups: Vec<GroupEntry>,
    pub(crate) group_entry: bool,
    redirection_cwd: Option<String>,
    group_closed: bool,
    /// An unrecognised command may have moved the shell since the last literal top-level cd.
    pub(crate) unproven_since_cd: bool,
}

impl ShellDirectoryState {
    pub(crate) fn new(cwd: Option<String>) -> Self {
        Self {
            cwd,
            stack: Some(Vec::new()),
            ..Self::default()
        }
    }

    /// Only directory changes within an active compound stage lose proof.
    pub(crate) fn compound_pipeline(&self) -> bool {
        self.branches.iter().any(|branch| branch.pipeline)
            || self.compound_pipeline_groups.iter().any(|&group| group)
    }

    pub(crate) fn redirect_cwd(&self) -> Option<&str> {
        if self.group_closed {
            self.redirection_cwd.as_deref()
        } else {
            self.cwd.as_deref()
        }
    }

    /// Resolve env's invocation directory without moving the parent shell.
    pub(crate) fn invocation_cwd(
        &self,
        parts: &[String],
        source_parts: &[String],
        base_cwd: Option<&str>,
    ) -> Option<String> {
        let directories = env_directory_operands(parts);
        let mut cwd = self.cwd.clone();
        if !directories.is_empty()
            && cwd.is_none()
            && !self.changed
            && let Some(base) = base_cwd
        {
            cwd = Some(base.to_owned());
        }
        for operand in &directories {
            cwd = Some(apply_cd(cwd.as_deref(), operand));
        }
        let raw_directories = env_directory_operands(source_parts);
        if directories.len() != raw_directories.len()
            || directories
                .iter()
                .zip(&raw_directories)
                .any(|(value, raw)| {
                    !raw_shell_word_is_literal(raw) || quoted_tilde_word(value, raw)
                })
        {
            return Some(UNRESOLVED_DIRECTORY.to_owned());
        }
        cwd
    }

    pub(crate) fn pipeline_stage(&self, before: Option<&str>, after: Option<&str>) -> bool {
        (before == Some("|") && !self.group_entry) || after == Some("|")
    }

    pub(crate) fn change(&mut self, target: Option<&str>) {
        self.cwd = Some(match target {
            Some(target) => apply_cd(self.cwd.as_deref(), target),
            None => UNRESOLVED_DIRECTORY.to_owned(),
        });
        if target.is_none() {
            self.stack = None;
        }
        self.mark_changed();
        if target.is_some() && self.groups.is_empty() && self.branches.is_empty() {
            self.unproven_since_cd = false;
        }
    }

    /// Run a relative program word from the literal directory the shell is proven in.
    ///
    /// Only a top-level stage outside a pipeline is trusted: a nested shell starts from
    /// its caller's cwd, which an unrecognised command may have moved. Without a proven
    /// directory the word stays relative and fails closed. Wrapped and dynamic words
    /// keep the words they were given. Leading NAME=value assignments do not change
    /// which word runs the program.
    pub(crate) fn anchor_program(
        &self,
        mut tokens: Vec<SpannedToken>,
        mut parts: Vec<String>,
        trusted: bool,
    ) -> (Vec<SpannedToken>, Vec<String>) {
        if !trusted || tokens.is_empty() || parts.is_empty() || !self.changed {
            return (tokens, parts);
        }
        if self.unproven_since_cd {
            return (tokens, parts);
        }
        let program_at = tokens
            .iter()
            .position(|spanned| !starts_with_assignment(&spanned.token.value))
            .unwrap_or(tokens.len());
        let Some(cwd) = self.cwd.as_deref() else {
            return (tokens, parts);
        };
        if program_at == tokens.len()
            || tokens[program_at].token.value != parts[0]
            || !(parts[0].starts_with("./") || parts[0].starts_with("../"))
            || !raw_shell_word_is_literal(&tokens[program_at].raw)
            || !cwd.starts_with('/')
        {
            return (tokens, parts);
        }
        let program = pure_path(&join(cwd, &parts[0]));
        tokens[program_at].token.value.clone_from(&program);
        tokens[program_at].raw.clone_from(&program);
        parts[0] = program;
        (tokens, parts)
    }

    /// Track literal pushes and pops; unknown stack operations lose proof.
    pub(crate) fn directory_command(&mut self, parts: &[String], uncertain: bool) {
        let name = parts[0].rsplit('/').next().unwrap_or(&parts[0]);
        if uncertain || self.opaque {
            self.invalidate();
        } else if name == "cd" {
            self.change(literal_cd_target(parts).as_deref());
        } else if name == "popd"
            && matches!(&parts[1..], [] | [_])
            && parts[1..].iter().all(|word| word == "--")
            && self.stack.as_ref().is_some_and(|stack| !stack.is_empty())
        {
            if let Some(stack) = self.stack.as_mut() {
                self.cwd = stack.pop().flatten();
            }
            self.mark_changed();
        } else if name == "pushd" {
            let mut arguments = &parts[1..];
            if arguments.first().is_some_and(|word| word == "--") {
                arguments = &arguments[1..];
            }
            let mut cd = vec!["cd".to_owned()];
            cd.extend_from_slice(arguments);
            let target = literal_cd_target(&cd);
            match target {
                Some(target) if arguments.len() == 1 && !is_stack_rotation(&target) => {
                    if let Some(stack) = self.stack.as_mut() {
                        stack.push(self.cwd.clone());
                    }
                    self.change(Some(&target));
                }
                _ if arguments.is_empty()
                    && self.stack.as_ref().is_some_and(|stack| !stack.is_empty()) =>
                {
                    if let Some(stack) = self.stack.as_mut() {
                        let previous = self.cwd.take();
                        self.cwd = stack.pop().flatten();
                        stack.push(previous);
                    }
                    self.mark_changed();
                }
                _ => self.invalidate(),
            }
        } else {
            self.invalidate();
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.cwd = Some(UNRESOLVED_DIRECTORY.to_owned());
        self.stack = None;
        self.mark_changed();
    }

    /// Calls and eval may change cwd without a provable literal exit directory.
    pub(crate) fn apply_opaque_change(&mut self, parts: &[String]) {
        let first = parts.first().map(String::as_str);
        if matches!(first, Some("eval" | "source" | "."))
            || (first == Some("shopt") && parts[1..].iter().any(|word| short_flag(word, 's')))
        {
            self.pipeline_subshell = false;
        }
        if clears_stack(parts) {
            self.stack = None;
            self.mark_changed();
        } else if self.changes_directory(parts, 0) {
            self.change(None);
        }
    }

    fn changes_directory(&self, parts: &[String], depth: usize) -> bool {
        let Some(first) = parts.first() else {
            return false;
        };
        if is_dynamic_program_word(first)
            || clears_stack(parts)
            || self.directory_functions.contains(first)
        {
            return true;
        }
        if first != "eval" {
            return false;
        }
        if parts[1..]
            .iter()
            .any(|word| contains_unexpanded_shell_reference(word) || word.contains('`'))
        {
            return true;
        }
        if depth >= SHELL_WRAPPER_DEPTH {
            return true;
        }
        let program = parts[1..].join(" ");
        let Ok(scan) = scan_shell_command(&program, ShellDialect::Bash) else {
            return true;
        };
        let segments = split_shell_segments(&scan.tokens);
        let Some(spanned) = spanned_segments(&segments, &scan, &program) else {
            return true;
        };
        let mut state = Self::new(None);
        if state.prepare_groups(&segments, &spanned, None).is_err() {
            return true;
        }
        for tokens in spanned {
            let tokens = state.conditional_tokens(tokens);
            let values: Vec<String> = tokens
                .into_iter()
                .map(|spanned| spanned.token.value)
                .collect();
            let command = strip_shell_wrappers(&values);
            if command
                .first()
                .is_some_and(|word| matches!(word.as_str(), "cd" | "pushd" | "popd"))
            {
                return true;
            }
            if self.changes_directory(&command, depth + 1) {
                return true;
            }
        }
        false
    }

    /// Keep script proof monotonic without assuming directory movement.
    pub(crate) fn mark_unproven(&mut self) {
        self.changed = true;
        self.unproven_since_cd = true;
    }

    /// Record directory movement in every enclosing branch.
    fn mark_changed(&mut self) {
        self.mark_unproven();
        self.list_changed = true;
        for index in (0..self.groups.len()).rev() {
            if let Some(changed) = self.pipeline_group_changes[index].as_mut() {
                *changed = true;
            }
            if self.groups[index].isolated {
                break;
            }
        }
        for frame in self.list_frames.iter_mut().rev() {
            frame.within = true;
            if frame.isolated {
                break;
            }
        }
        for entry in &self.groups {
            if let Some(function) = &entry.function {
                self.directory_functions.insert(function.clone());
            }
        }
        for branch in &mut self.branches {
            branch.altered = true;
            branch.condition_altered |= branch.in_condition;
        }
    }

    fn restore(&mut self, kind: BranchKind) {
        if let Some(branch) = self.branches.last().filter(|branch| branch.kind == kind) {
            self.cwd.clone_from(&branch.cwd);
            self.stack.clone_from(&branch.stack);
        }
    }

    fn close(&mut self, kind: BranchKind) {
        if self
            .branches
            .last()
            .is_some_and(|branch| branch.kind == kind)
        {
            let Some(branch) = self.branches.pop() else {
                return;
            };
            if branch.altered {
                if let Some(loop_id) = branch.loop_id {
                    self.altered_loops.insert(loop_id);
                }
                self.cwd = Some(UNRESOLVED_DIRECTORY.to_owned());
                self.stack = None;
            } else {
                self.cwd = branch.cwd;
                self.stack = branch.stack;
            }
        }
    }
}

/// Each segment's tokens with their source spans and raw text; `None` where the
/// scan's tokens and spans disagree, which Python's `zip(strict=True)` refuses.
pub(crate) fn spanned_segments(
    segments: &[ShellSegment],
    scan: &ShellScan,
    command: &str,
) -> Option<Vec<Vec<SpannedToken>>> {
    if scan.tokens.len() != scan.spans.len() {
        return None;
    }
    let text = super::syntax::ShellText::new(command);
    Some(
        segments
            .iter()
            .map(|segment| {
                segment
                    .tokens
                    .iter()
                    .zip(&segment.positions)
                    .map(|(token, &position)| {
                        let span = scan.spans[position];
                        SpannedToken {
                            token: token.clone(),
                            span,
                            raw: text.slice(span.0, span.1).to_owned(),
                        }
                    })
                    .collect()
            })
            .collect(),
    )
}

fn starts_with_assignment(word: &str) -> bool {
    let mut chars = word.chars();
    if !chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
    {
        return false;
    }
    for ch in chars {
        if ch == '=' {
            return true;
        }
        if !(ch.is_ascii_alphanumeric() || ch == '_') {
            return false;
        }
    }
    false
}

/// `re.fullmatch(r"[+-]\d+", target)`: Python's `\d` is the decimal class `Nd`, narrower
/// than `str.isdigit()`.
fn is_stack_rotation(target: &str) -> bool {
    static ROTATION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[+-]\p{Nd}+\z").expect("stack rotation pattern"));
    ROTATION.is_match(target)
}

/// Whether a cwd-tracking fixed pattern accepts `subject`; `None` for another id.
#[cfg(feature = "test-support")]
pub(in crate::normalize) fn fixed_regex(id: &str, subject: &str) -> Option<bool> {
    Some(match id {
        "cwd_function_header" => groups::FUNCTION_HEADER.is_match(subject),
        "cwd_case_separator" => branches::ends_case_arm(subject),
        "cwd_assignment" => starts_with_assignment(subject),
        "cwd_stack_offset" => is_stack_rotation(subject),
        _ => return None,
    })
}

/// A short option cluster (`-x`, not `--x`) that contains `flag`.
fn short_flag(word: &str, flag: char) -> bool {
    word.starts_with('-') && !word.starts_with("--") && word[1..].contains(flag)
}

fn clears_stack(parts: &[String]) -> bool {
    parts.first().is_some_and(|first| first == "dirs")
        && parts[1..].iter().any(|word| short_flag(word, 'c'))
}

/// `_literal_cd_target`: the single literal `cd` target, if the command proves one.
pub(crate) fn literal_cd_target(parts: &[String]) -> Option<String> {
    let first = parts.first()?;
    if first.rsplit('/').next() != Some("cd") {
        return None;
    }
    let positional: Vec<&String> = parts[1..]
        .iter()
        .filter(|part| !part.is_empty() && !part.starts_with('-'))
        .collect();
    let [target] = positional.as_slice() else {
        return None;
    };
    (!target.contains(['$', '`', '*', '?', '[', ']', '{', '}', ';'])).then(|| (*target).clone())
}

/// `_apply_cd`: the directory a literal `cd` target names from `cwd`.
pub(crate) fn apply_cd(cwd: Option<&str>, target: &str) -> String {
    let expanded;
    let mut target = target;
    if target.starts_with('~') {
        expanded = expand_user(target);
        if expanded.starts_with('~') {
            return UNRESOLVED_DIRECTORY.to_owned();
        }
        target = &expanded;
    }
    if target.starts_with('/') {
        return normpath(target);
    }
    match cwd {
        Some(cwd) if !cwd.is_empty() => join_cwd(cwd, target),
        _ => normpath(target),
    }
}

/// `posixpath.expanduser`: the path unchanged when the home cannot be found.
fn expand_user(path: &str) -> String {
    let end = path[1..].find('/').map_or(path.len(), |index| index + 1);
    let Some(home) = home_of(&path[1..end]).and_then(|home| home.into_string().ok()) else {
        return path.to_owned();
    };
    let expanded = format!("{}{}", home.trim_end_matches('/'), &path[end..]);
    if expanded.is_empty() {
        "/".to_owned()
    } else {
        expanded
    }
}

/// `$HOME` (even empty) for the current user, else the password database entry.
#[cfg(unix)]
fn home_of(user: &str) -> Option<std::ffi::OsString> {
    use nix::unistd::{Uid, User};
    if user.is_empty() {
        if let Some(home) = std::env::var_os("HOME") {
            return Some(home);
        }
        return User::from_uid(Uid::current())
            .ok()
            .flatten()
            .map(|entry| entry.dir.into_os_string());
    }
    User::from_name(user)
        .ok()
        .flatten()
        .map(|entry| entry.dir.into_os_string())
}

#[cfg(not(unix))]
fn home_of(user: &str) -> Option<std::ffi::OsString> {
    if user.is_empty() {
        std::env::var_os("HOME")
    } else {
        None
    }
}

/// The top-level shell's `touch` directories, replayed through this state in the
/// canonical driver's call order (coordinator rulings 2c0d61a9 and e5a44bb8). Only the
/// calls a corpus `top_level` row can observe are replayed: with no base directory and
/// no program anchoring, `mark_unproven` changes nothing these rows read; there are no
/// function bodies, loops, assignments or substitutions in them. The canonical driver
/// replaces this replay, and its corpus rows then assert through it.
#[cfg(feature = "test-support")]
pub fn directory_segments(input: &serde_json::Value) -> Result<serde_json::Value, String> {
    use serde_json::{Value, json};

    let text = |field: &str| {
        input[field]
            .as_str()
            .ok_or_else(|| format!("{field} needs a string"))
    };
    let (command, start_cwd) = (text("command")?, text("cwd")?);
    let known = |cwd: Option<&str>| match cwd {
        Some(UNRESOLVED_DIRECTORY) | None => Value::Null,
        Some(cwd) => json!(cwd),
    };
    let scan =
        scan_shell_command(command, ShellDialect::Bash).map_err(|error| format!("{error:?}"))?;
    let segments = split_shell_segments(&scan.tokens);
    let spanned = spanned_segments(&segments, &scan, command).ok_or("unpaired token spans")?;
    let mut state = ShellDirectoryState::new(Some(start_cwd.to_owned()));
    state
        .prepare_groups(&segments, &spanned, Some((command, &scan)))
        .map_err(|error| format!("{error:?}"))?;
    let gap_between = |from: usize, to: usize| {
        scan.tokens[from..to]
            .iter()
            .map(|token| token.value.as_str())
            .collect::<String>()
    };
    let mut writes = Vec::new();
    let (mut case_depth, mut pending, mut previous_end) = (0, false, 0);
    for (index, segment) in segments.iter().enumerate() {
        let consuming_pattern = pending;
        let first = segment.positions.first().copied().unwrap_or(previous_end);
        let gap = gap_between(previous_end, first);
        previous_end = segment
            .positions
            .last()
            .map_or(previous_end, |last| last + 1);
        state.end_list(segment.separator_before.as_deref());
        let arm_tokens;
        (arm_tokens, case_depth, pending) = state
            .compound_tokens(spanned[index].clone(), &gap, case_depth, pending, command)
            .map_err(|error| format!("{error:?}"))?;
        let arm_gap = gap.contains(";;") || gap.contains(";&");
        let before = if (consuming_pattern && !pending) || (case_depth > 0 && arm_gap) {
            Some(";")
        } else {
            segment.separator_before.as_deref()
        };
        let next = segments.get(index + 1);
        let mut next_separator = next.and_then(|next| next.separator_before.as_deref());
        if let Some(next_start) = next
            .filter(|_| case_depth > 0)
            .and_then(|next| next.positions.first())
        {
            let next_gap = gap_between(previous_end, *next_start);
            if next_gap.contains(";&") && !next_gap.starts_with('&') {
                next_separator = Some(";");
            }
        }
        let raw_parts: Vec<String> = arm_tokens
            .iter()
            .map(|token| token.token.value.clone())
            .collect();
        let in_pipeline =
            state.pipeline_stage(before, next_separator) || next_separator == Some("&");
        let separates_next = matches!(next_separator, Some("|" | "&"));
        let exits = matches!(
            raw_parts.first().map(String::as_str),
            Some("exit" | "return")
        );
        state.sequence_separator(before, exits && !separates_next);
        let source_parts: Vec<String> = arm_tokens.iter().map(|token| token.raw.clone()).collect();
        let parts = strip_shell_wrappers(&raw_parts);
        let env_directories = env_directory_operands(&raw_parts);
        let segment_cwd = state.invocation_cwd(&raw_parts, &source_parts, None);
        let Some(program) = parts.first() else {
            continue;
        };
        if matches!(program.rsplit('/').next(), Some("cd" | "pushd" | "popd")) {
            if before == Some("|")
                && !state.group_entry
                && !separates_next
                && env_directories.is_empty()
                && !state.pipeline_subshell
            {
                state.invalidate();
            }
            let backgrounded = matches!(before, Some("||" | "&"));
            if env_directories.is_empty()
                && !in_pipeline
                && matches!(before, None | Some("&&" | ";" | "\n" | "|" | "||" | "&"))
                && (!backgrounded || !separates_next)
            {
                let raw_tail = &source_parts[source_parts.len().saturating_sub(parts.len())..];
                let uncertain = backgrounded
                    || parts
                        .iter()
                        .zip(raw_tail)
                        .any(|(value, raw)| quoted_tilde_word(value, raw));
                state.directory_command(&parts, uncertain);
                state.list_conditional |= before == Some("&&") || state.in_conditional;
            }
            continue;
        }
        if program == "touch" {
            writes.push(json!({
                "redirect_cwd": known(state.redirect_cwd()),
                "invocation_cwd": known(segment_cwd.as_deref()),
            }));
        }
        state.apply_opaque_change(&parts);
    }
    Ok(json!({ "write_segments": writes }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `anchor_program` outcomes recorded from CPython 3.14.3 after `cd repo` from
    /// `/srv/app`; `parts` drops leading assignments as the driver's words do.
    #[test]
    fn anchored_programs_match_python() {
        let anchored = |state: &ShellDirectoryState, command: &str| {
            let scan = scan_shell_command(command, ShellDialect::Bash).expect("scan");
            let segments = split_shell_segments(&scan.tokens);
            let tokens = spanned_segments(&segments, &scan, command)
                .expect("spans")
                .remove(0);
            let parts = tokens
                .iter()
                .map(|spanned| spanned.token.value.clone())
                .filter(|word| !word.contains('='))
                .collect();
            state.anchor_program(tokens, parts, true).1
        };
        let mut moved = ShellDirectoryState::new(Some("/srv/app".to_owned()));
        moved.change(Some("repo"));
        assert_eq!(
            anchored(&moved, "FOO=1 ./run.sh go"),
            ["/srv/app/repo/run.sh", "go"]
        );
        assert_eq!(
            anchored(&moved, "../bin/tool"),
            ["/srv/app/repo/../bin/tool"]
        );
        assert_eq!(anchored(&moved, "./\"run\".sh"), ["/srv/app/repo/run.sh"]);
        let unmoved = ShellDirectoryState::new(Some("/srv/app".to_owned()));
        assert_eq!(anchored(&unmoved, "./run.sh"), ["./run.sh"]);
    }
}
