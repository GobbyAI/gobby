//! And-or lists, case arms, conditionals and loops: where a branch saves the
//! directory it entered with and where branches join.

use super::{Branch, BranchKind, GroupEntry, ListFrame, ShellDirectoryState};
use crate::normalize::ShellParseError;
use crate::normalize::compound::{SpannedToken, case_arm_tokens};
use crate::normalize::env::UNRESOLVED_DIRECTORY;

impl ShellDirectoryState {
    /// A cd that ran only after another command leaves cwd unknown once its list ends.
    pub(crate) fn end_list(&mut self, before: Option<&str>) {
        if !matches!(before, Some("&&" | "||" | "|")) && self.list_conditional {
            self.invalidate();
            self.list_conditional = false;
        }
    }

    /// Invalidate uncertain cwd only for changes in the current and-or list.
    pub(crate) fn sequence_separator(&mut self, before: Option<&str>, terminates: bool) {
        match before {
            None | Some(";" | "\n") => self.list_changed = false,
            Some(separator @ ("||" | "&")) => {
                let exits = separator == "||" && terminates;
                if self.list_changed && !exits {
                    self.invalidate();
                }
                if exits && !self.in_conditional {
                    self.list_conditional = false;
                }
                if separator == "&" {
                    self.list_changed = false;
                }
            }
            Some("&&" | "|") => {}
            Some(_) => self.invalidate(),
        }
        for isolated in std::mem::take(&mut self.list_ops) {
            match isolated {
                None => {
                    if let Some(frame) = self.list_frames.pop() {
                        self.list_changed = frame.parent || (frame.within && !frame.isolated);
                        self.in_conditional = frame.conditional;
                    }
                }
                Some(isolated) => {
                    self.list_frames.push(ListFrame {
                        parent: self.list_changed,
                        within: false,
                        isolated,
                        conditional: self.in_conditional,
                    });
                    self.list_changed = false;
                    self.in_conditional |= matches!(before, Some("&&" | "||"));
                }
            }
        }
    }

    /// Consume a segment's case and conditional syntax, leaving its command words.
    pub(crate) fn compound_tokens(
        &mut self,
        tokens: Vec<SpannedToken>,
        gap: &str,
        case_depth: usize,
        pending: bool,
        command: &str,
    ) -> Result<(Vec<SpannedToken>, usize, bool), ShellParseError> {
        self.group_entry = false;
        self.redirection_cwd.clone_from(&self.cwd);
        self.group_closed = false;
        self.case_boundary(&tokens, gap);
        let new_arm = pending || gap.contains(";;") || gap.contains(";&");
        let (mut tokens, mut case_depth, mut pending) =
            case_arm_tokens(&tokens, case_depth, new_arm, command)?;
        while !tokens.is_empty() {
            tokens = self.conditional_tokens(tokens);
            let Some(first) = tokens.first() else {
                break;
            };
            if first.token.quoted || !matches!(first.token.value.as_str(), "case" | "esac") {
                break;
            }
            self.case_boundary(&tokens, "");
            (tokens, case_depth, pending) = case_arm_tokens(&tokens, case_depth, false, command)?;
        }
        Ok((tokens, case_depth, pending))
    }

    /// Snapshot case entry, reset exclusive arms, and join their exit states.
    fn case_boundary(&mut self, tokens: &[SpannedToken], gap: &str) {
        let Some(first) = tokens.first() else {
            return;
        };
        if !first.token.quoted && first.token.value == "esac" {
            self.close(BranchKind::Case);
            self.list_ops.push(None);
        } else if !first.token.quoted && first.token.value == "case" {
            let pipeline = self.compound_pipeline_openers.contains(&first.span.0);
            self.branches.push(Branch::new(
                BranchKind::Case,
                self.cwd.clone(),
                self.stack.clone(),
                pipeline,
            ));
            self.list_ops.push(Some(false));
        } else if ends_case_arm(gap) {
            self.restore(BranchKind::Case);
        }
    }

    /// Remove executable if/elif prefixes while restoring branch entry cwd.
    pub(crate) fn conditional_tokens(
        &mut self,
        mut tokens: Vec<SpannedToken>,
    ) -> Vec<SpannedToken> {
        let mut at = 0;
        while let Some(first) = tokens.get(at).filter(|first| !first.token.quoted) {
            if let Some(&header) = self.function_headers.get(&first.span.0) {
                at += header;
                continue;
            }
            let key = first.span.0;
            match first.token.value.as_str() {
                "if" => {
                    let pipeline = self.compound_pipeline_openers.contains(&key);
                    let mut branch = Branch::new(
                        BranchKind::If,
                        self.cwd.clone(),
                        self.stack.clone(),
                        pipeline,
                    );
                    branch.in_condition = true;
                    self.branches.push(branch);
                    self.list_ops.push(Some(false));
                }
                word @ ("else" | "elif") => {
                    let elif = word == "elif";
                    self.restore(BranchKind::If);
                    if let Some(branch) = self
                        .branches
                        .last_mut()
                        .filter(|branch| branch.kind == BranchKind::If)
                    {
                        if branch.condition_altered {
                            self.cwd = Some(UNRESOLVED_DIRECTORY.to_owned());
                            self.stack = None;
                        }
                        branch.in_condition = elif;
                    }
                }
                "fi" => {
                    self.close(BranchKind::If);
                    self.list_ops.push(None);
                }
                "then" => {
                    if let Some(branch) = self
                        .branches
                        .last_mut()
                        .filter(|branch| branch.kind == BranchKind::If)
                    {
                        branch.cwd.clone_from(&self.cwd);
                        branch.stack.clone_from(&self.stack);
                        branch.in_condition = false;
                    }
                }
                word @ ("for" | "select" | "while" | "until") => {
                    let pipeline = self.compound_pipeline_openers.contains(&key);
                    let mut branch = Branch::new(
                        BranchKind::Loop,
                        self.cwd.clone(),
                        self.stack.clone(),
                        pipeline,
                    );
                    branch.loop_id = Some(self.loops_opened);
                    self.branches.push(branch);
                    self.list_ops.push(Some(false));
                    self.loops_opened += 1;
                    if matches!(word, "for" | "select") {
                        break; // Keep the header for loop binding attribution.
                    }
                    self.enter_loop_body();
                }
                "done" => {
                    self.close(BranchKind::Loop);
                    self.list_ops.push(None);
                }
                "do" => self.enter_loop_body(),
                "!" => {}
                "time" => {
                    at += 1;
                    for option in ["-p", "--"] {
                        if tokens
                            .get(at)
                            .is_some_and(|next| !next.token.quoted && next.token.value == option)
                        {
                            at += 1;
                        }
                    }
                    continue;
                }
                "{" => self.open_group(key),
                "}" => self.close_group(),
                _ => break,
            }
            at += 1;
        }
        tokens.drain(..at.min(tokens.len()));
        tokens
    }

    fn open_group(&mut self, group: usize) {
        let pipeline = self.compound_pipeline() || self.compound_pipeline_openers.contains(&group);
        self.compound_pipeline_groups.push(pipeline);
        let isolated = self.group_isolation.get(&group).copied().unwrap_or(false);
        let function = self.group_functions.get(&group).cloned();
        self.pipeline_group_changes.push(
            (self.group_last_pipeline.contains(&group) && !self.pipeline_subshell).then_some(false),
        );
        let scoped = function.is_some();
        self.groups.push(GroupEntry {
            cwd: self.cwd.clone(),
            changed: self.changed,
            // An unisolated group never restores its entry, so it keeps the live branches.
            branches: if isolated {
                std::mem::take(&mut self.branches)
            } else {
                Vec::new()
            },
            function,
            isolated,
            list_conditional: self.list_conditional,
            stack: self.stack.clone(),
        });
        self.group_entry = true;
        self.list_ops.push(Some(isolated));
        if scoped && self.function_scope_unknown {
            self.cwd = Some(UNRESOLVED_DIRECTORY.to_owned());
            self.stack = None;
            self.mark_unproven();
        }
    }

    fn close_group(&mut self) {
        if let Some(entry) = self.groups.pop() {
            self.compound_pipeline_groups.pop();
            let pipeline_changed = self.pipeline_group_changes.pop().flatten();
            self.redirection_cwd.clone_from(&entry.cwd);
            self.group_closed = true;
            if entry.isolated {
                self.cwd = entry.cwd;
                self.changed = entry.changed;
                self.branches = entry.branches;
                self.list_conditional = entry.list_conditional;
                self.stack = entry.stack;
            }
            if pipeline_changed == Some(true) {
                self.invalidate();
            }
        }
        self.group_entry = false;
        self.list_ops.push(None);
    }

    fn enter_loop_body(&mut self) {
        let unstable = self.branches.last().is_some_and(|branch| {
            branch.kind == BranchKind::Loop
                && branch
                    .loop_id
                    .is_some_and(|loop_id| self.unstable_loops.contains(&loop_id))
        });
        if unstable {
            self.cwd = Some(UNRESOLVED_DIRECTORY.to_owned());
            self.stack = None;
            self.mark_unproven();
        }
    }
}

/// `re.search(r";;(?!&)", gap)`: an arm terminator that is not a fallthrough.
pub(super) fn ends_case_arm(gap: &str) -> bool {
    gap.match_indices(";;")
        .any(|(at, _)| !gap[at + 2..].starts_with('&'))
}
