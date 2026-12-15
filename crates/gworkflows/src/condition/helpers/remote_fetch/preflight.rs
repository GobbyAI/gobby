//! Whole-input hazards that must be recognized before a data exemption can match.

use std::collections::BTreeSet;

use crate::normalize::cwd::SHELL_WRAPPER_DEPTH;
use crate::normalize::{
    Reading, SHELLS, ShellParseError, shell_command_name, shell_execution, shell_input_scripts,
    wrapper_scripts,
};

use super::shell::{
    Capture, Captures, DECLARATIONS, FETCHERS, Script, capture_words, check_input_length,
    contains_capture, data_consumer, dynamic_command_word, file_key, higher_descriptor, slice_end,
};
use super::{ScanError, ScanResult};

regexes! {
    SET_OPTIONS: r"\A[-+][a-zA-Z]+\z";
    SHELL_COMMAND_OPTION: r"\A-[a-zA-Z]*c[a-zA-Z]*\z";
    NAME_REFERENCE_OPTION: r"\A-[a-zA-Z]*n[a-zA-Z]*\z";
    DESCRIPTOR_PATH: r"\A/(?:dev/fd|proc/[^/]+/fd)/(.*)\z";
}

#[derive(Default)]
pub(super) struct Preflight {
    pub(super) fetch: bool,
    pub(super) deferred: bool,
    pub(super) descriptor: bool,
    seen: BTreeSet<String>,
}

fn allexport_toggle(words: &[String], captures: &Captures) -> ScanResult<bool> {
    let option = |word: &str| {
        if contains_capture(word, captures) {
            return Err(ScanError::Parse);
        }
        let name = word.to_lowercase().replace('_', "");
        Ok(name.strip_prefix("no").unwrap_or(&name) == "allexport")
    };
    if matches!(words[0].as_str(), "setopt" | "unsetopt") {
        for word in &words[1..] {
            if option(word)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if words[0] != "set" {
        return Ok(false);
    }
    let mut index = 1;
    while let Some(word) = words.get(index) {
        if word == "--" {
            break;
        }
        if contains_capture(word, captures) {
            return Err(ScanError::Parse);
        }
        if !SET_OPTIONS.is_match(word) {
            break;
        }
        if word.contains('a') {
            return Ok(true);
        }
        if word.ends_with('o')
            && let Some(value) = words.get(index + 1)
        {
            if option(value)? {
                return Ok(true);
            }
            index += 1;
        }
        index += 1;
    }
    Ok(false)
}

fn shell_c_wrapper(words: &[String], captures: &Captures) -> ScanResult<bool> {
    let execution =
        shell_execution(words, false, false).ok_or(ShellParseError::UnclosedWordExpansion)?;
    if execution.command.is_some() {
        return Ok(true);
    }
    let end = execution
        .script_word
        .as_ref()
        .and_then(|script| words.iter().position(|word| word == script))
        .unwrap_or(words.len());
    if words
        .iter()
        .take(end + 1)
        .skip(1)
        .any(|word| contains_capture(word, captures))
        || words
            .iter()
            .take(end)
            .skip(1)
            .any(|word| SHELL_COMMAND_OPTION.is_match(word))
    {
        return Err(ScanError::Parse);
    }
    Ok(false)
}

fn descriptor_path(word: &str, captures: &Captures) -> bool {
    let path = file_key(word);
    DESCRIPTOR_PATH.captures(&path).is_some_and(|path| {
        higher_descriptor(&path[1])
            || contains_capture(&path[1], captures)
            || path[1].contains(['$', '`'])
    })
}

fn preflight_segments(script: &Script<'_>) -> ScanResult<Vec<Vec<usize>>> {
    let tokens = &script.scan.tokens;
    let mut cases = Vec::new();
    let mut bodies = Vec::new();
    for (first, last) in script.segments() {
        let segment: Vec<_> = (first..=last).collect();
        let mut head = segment.as_slice();
        loop {
            head = script.command_tokens(head);
            let Some(&first) = head.first() else { break };
            if !tokens[first].quoted && tokens[first].value == "case" {
                let marker = head
                    .iter()
                    .skip(1)
                    .position(|&index| !tokens[index].quoted && tokens[index].value == "in")
                    .ok_or(ShellParseError::UnclosedWordExpansion)?;
                cases.push(true);
                head = &head[marker + 2..];
            } else if !tokens[first].quoted && tokens[first].value == "esac" {
                cases.pop().ok_or(ShellParseError::UnclosedWordExpansion)?;
                head = &head[1..];
            } else if let Some(branch) = cases.last_mut().filter(|branch| **branch) {
                let closing = head
                    .iter()
                    .position(|&index| !tokens[index].quoted && tokens[index].value.ends_with(')'));
                if let Some(closing) = closing {
                    head = &head[closing + 1..];
                    *branch = false;
                } else {
                    head = &[];
                }
            } else {
                break;
            }
        }
        if !head.is_empty() {
            bodies.push(head.to_vec());
        }
        if let Some(branch) = cases.last_mut()
            && let [first, second, ..] = &tokens[last + 1..]
            && first.value == ";"
            && matches!(second.value.as_str(), ";" | "&")
        {
            *branch = true;
        }
    }
    if !cases.is_empty() {
        return Err(ScanError::Parse);
    }
    Ok(bodies)
}

impl Preflight {
    fn capture(&mut self, capture: &Capture, depth: usize) -> ScanResult<()> {
        if depth > SHELL_WRAPPER_DEPTH {
            return Err(ScanError::Parse);
        }
        if capture.variable || capture.arithmetic {
            let (_, captures) = capture_words(&capture.body, None)?;
            for (_, child) in &captures {
                self.capture(child, depth + 1)?;
            }
        } else {
            self.scan(&capture.body, depth + 1)?;
        }
        Ok(())
    }

    pub(super) fn scan(&mut self, command: &str, depth: usize) -> ScanResult<()> {
        check_input_length(command)?;
        if depth > SHELL_WRAPPER_DEPTH {
            return Err(ScanError::Parse);
        }
        if !self.seen.insert(command.to_owned()) {
            return Ok(());
        }
        let (rendered, captures) = capture_words(command, Some(&mut self.descriptor))?;
        for (_, capture) in &captures {
            self.capture(capture, depth)?;
        }
        let script = Script::new(&rendered)?;
        let mut scripts: BTreeSet<_> = shell_input_scripts(&rendered, Reading::Python)?
            .into_iter()
            .collect();
        for body in preflight_segments(&script)? {
            for stage in script.pipeline(&body) {
                self.deferred |= script.function_definition(&script.original_head(&stage))?;
                let argv = script.stage_words(&stage)?;
                let name = argv
                    .words
                    .first()
                    .map_or("", |word| shell_command_name(word));
                for (index, value) in argv.values.iter().enumerate() {
                    if ((index as isize) < argv.offset || DECLARATIONS.contains(&name))
                        && let Some(options) = value.strip_prefix("SHELLOPTS=")
                    {
                        if contains_capture(value, &captures) {
                            return Err(ScanError::Parse);
                        }
                        self.deferred |= options
                            .split(':')
                            .any(|item| item.to_lowercase().replace('_', "") == "allexport");
                    }
                }
                if let Some(first) = argv.words.first() {
                    self.fetch |= FETCHERS.contains(&name);
                    let command_index = if argv.offset < 0 {
                        argv.head.len().checked_add_signed(argv.offset)
                    } else {
                        Some(argv.offset as usize)
                    };
                    let raw = command_index
                        .and_then(|index| argv.head.get(index))
                        .map(|&index| script.raw(index))
                        .ok_or(ShellParseError::UnclosedWordExpansion)?;
                    let prefix_end = slice_end(argv.protected.len(), argv.offset + 1);
                    self.deferred |= argv.protected[..prefix_end].iter().any(|word| {
                        matches!(word.as_str(), "trap" | "eval" | "source" | "." | "alias")
                    }) || contains_capture(first, &captures)
                        || dynamic_command_word(raw)?
                        || (matches!(name, "declare" | "typeset" | "local")
                            && argv.words[1..]
                                .iter()
                                .any(|word| NAME_REFERENCE_OPTION.is_match(word)))
                        || allexport_toggle(&argv.words, &captures)?
                        || (SHELLS.contains(&name) && shell_c_wrapper(&argv.words, &captures)?);
                    scripts.extend(wrapper_scripts(std::slice::from_ref(&argv.protected), true));
                    for heredoc in script.heredocs(&stage) {
                        if !data_consumer(&argv.words) {
                            scripts.insert(heredoc.text.clone());
                        } else if !heredoc.quoted {
                            let (_, children) = capture_words(&heredoc.text, None)?;
                            for (_, child) in &children {
                                self.capture(child, depth)?;
                            }
                        }
                    }
                }
                for token in script.tokens(&stage) {
                    self.descriptor |= descriptor_path(&token.value, &captures);
                    if !token.quoted
                        && !token.value.starts_with("((")
                        && let Some(body) = token
                            .value
                            .strip_prefix('(')
                            .and_then(|body| body.strip_suffix(')'))
                    {
                        scripts.insert(body.to_owned());
                    }
                }
            }
        }
        for script in scripts {
            self.scan(&script, depth + 1)?;
        }
        Ok(())
    }
}
