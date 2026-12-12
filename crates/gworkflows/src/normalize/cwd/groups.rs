//! Brace groups and pipeline stages, identified before any brace is consumed.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::ShellDirectoryState;
use crate::normalize::compound::{SpannedToken, case_arm_tokens};
use crate::normalize::segments::ShellSegment;
use crate::normalize::syntax::ShellText;
use crate::normalize::{ShellParseError, ShellScan};

/// `(?:function\s+([^\s()]+)(?:\s*\(\s*\))?|([^\s()]+)\s*\(\s*\))`, where Python's `\s`
/// also matches the information separators `\x1c`-`\x1f`.
pub(super) static FUNCTION_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A(?:function[\s\x1c-\x1f]+([^\s\x1c-\x1f()]+)(?:[\s\x1c-\x1f]*\([\s\x1c-\x1f]*\))?",
        r"|([^\s\x1c-\x1f()]+)[\s\x1c-\x1f]*\([\s\x1c-\x1f]*\))\z",
    ))
    .expect("function header pattern")
});

const COMPOUND_OPENERS: &[&str] = &["case", "if", "while", "until", "for", "select", "{"];
const BRACE_PREFIXES: &[&str] = &[
    "{", "}", "if", "elif", "then", "else", "do", "while", "until", "!",
];

impl ShellDirectoryState {
    /// Identify pipeline members and function bodies before consuming braces.
    ///
    /// `command` is the scanned source for a top-level program, whose case arms are
    /// stripped here as the segment loop will strip them; `None` for a nested `eval`
    /// program, which Python scans without spans.
    pub(crate) fn prepare_groups(
        &mut self,
        segments: &[ShellSegment],
        spanned: &[Vec<SpannedToken>],
        source: Option<(&str, &ShellScan)>,
    ) -> Result<(), ShellParseError> {
        let original: HashSet<usize> = source
            .map(|(_, scan)| scan.spans.iter().map(|span| span.0).collect())
            .unwrap_or_default();
        let text = source.map(|(command, _)| ShellText::new(command));
        let mut openings: Vec<(usize, usize)> = Vec::new();
        let (mut case_depth, mut pending, mut previous_end) = (0usize, false, 0usize);
        for (index, segment) in segments.iter().enumerate() {
            let segment_tokens = &spanned[index];
            let mut tokens = segment_tokens.clone();
            let mut before = segment.separator_before.as_deref();
            if let (Some((command, _)), Some(text)) = (source, &text) {
                let consuming_pattern = pending;
                let start = tokens
                    .iter()
                    .map(|token| token.span.0)
                    .min()
                    .unwrap_or_default();
                let gap = text.slice(previous_end, start);
                previous_end = tokens
                    .iter()
                    .map(|token| token.span.1)
                    .max()
                    .unwrap_or_default();
                let arm = gap.contains(";;") || gap.contains(";&");
                (tokens, case_depth, pending) =
                    case_arm_tokens(&tokens, case_depth, pending || arm, command)?;
                if (consuming_pattern && !pending) || (case_depth > 0 && arm) {
                    before = Some(";");
                }
            }
            if before == Some("|") {
                for (position, token) in segment_tokens.iter().enumerate() {
                    let prefix = &segment_tokens[..position];
                    if token.token.quoted || !brace_command_position(prefix) {
                        break;
                    }
                    if COMPOUND_OPENERS.contains(&token.token.value.as_str()) {
                        // Plain brace stages already have precise directory tracking.
                        if token.token.value != "{" || !prefix.is_empty() {
                            self.compound_pipeline_openers.insert(token.span.0);
                        }
                        break;
                    }
                }
            }
            for (position, token) in tokens.iter().enumerate() {
                if token.token.quoted {
                    continue;
                }
                if token.token.value == "{" {
                    let group = token.span.0;
                    let header_tokens: &[SpannedToken] = if position > 0 {
                        &tokens[..position]
                    } else if index > 0 {
                        &spanned[index - 1]
                    } else {
                        &[]
                    };
                    let mut function = None;
                    if source.is_some()
                        && let Some(name) = self.function_bodies.get(&token.span.0)
                    {
                        self.group_functions.insert(group, name.clone());
                        function = Some(name.clone());
                    }
                    if function.is_none() {
                        function =
                            self.function_header(header_tokens, group, &original, source.is_some());
                    }
                    if function.is_none() && !brace_command_position(&tokens[..position]) {
                        continue; // A brace argument cannot consume a later group's closer.
                    }
                    openings.push((index, group));
                    let first_group = !tokens[..position]
                        .iter()
                        .any(|prior| prior.token.value == "{" && !prior.token.quoted);
                    let piped_first = before == Some("|") && first_group;
                    if piped_first && function.is_none() {
                        self.group_last_pipeline.insert(group);
                    }
                    self.group_isolation
                        .insert(group, piped_first || function.is_some());
                } else if token.token.value == "}" && brace_command_position(&tokens[..position]) {
                    let Some((_, opener)) = openings.pop() else {
                        continue;
                    };
                    if let Some(next) = segments.get(index + 1) {
                        let after = next.separator_before.as_deref();
                        if after == Some("|") {
                            self.group_isolation.insert(opener, true);
                        }
                        if matches!(after, Some("|" | "&")) {
                            self.group_last_pipeline.remove(&opener);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The function a brace's header names, recording the header's length so the
    /// segment loop can skip it.
    ///
    /// Python keys a header by its first token's identity. Case-arm retokenization makes
    /// fresh tokens on each call, so only a header that starts on a scanned token is
    /// ever found again; a nested `eval` program keeps its tokens' identity throughout.
    fn function_header(
        &mut self,
        header_tokens: &[SpannedToken],
        group: usize,
        original: &HashSet<usize>,
        retokenized: bool,
    ) -> Option<String> {
        for start in 0..header_tokens.len() {
            let header = &header_tokens[start..];
            let text = header
                .iter()
                .map(|token| token.token.value.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let Some(captures) = FUNCTION_HEADER.captures(&text) else {
                continue;
            };
            if header.iter().any(|token| token.token.quoted) {
                continue;
            }
            let name = captures
                .get(1)
                .or_else(|| captures.get(2))
                .map(|name| name.as_str().to_owned())?;
            self.group_functions.insert(group, name.clone());
            let first = header[0].span.0;
            if !retokenized || original.contains(&first) {
                self.function_headers.insert(first, header.len());
            }
            return Some(name);
        }
        None
    }
}

/// Recognize the control prefixes consumed before a command-position brace.
pub(super) fn brace_command_position(prefix: &[SpannedToken]) -> bool {
    let mut index = 0;
    while index < prefix.len() {
        let token = &prefix[index].token;
        if token.quoted {
            return false;
        }
        if token.value == "time" {
            index += 1;
            for option in ["-p", "--"] {
                if prefix
                    .get(index)
                    .is_some_and(|next| !next.token.quoted && next.token.value == option)
                {
                    index += 1;
                }
            }
            continue;
        }
        if !BRACE_PREFIXES.contains(&token.value.as_str()) {
            return false;
        }
        index += 1;
    }
    true
}
