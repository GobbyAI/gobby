//! Bounded reads of shell script bodies and shell program decoding
//! (`shell_execution.py:79-95,127-138,212-224,267-356`).

use super::commands::shell_command_name;
use super::words::{UnwrapOptions, unwrap};
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};
use std::path::{Path, PathBuf};

pub(crate) const SCRIPT_BODY_LIMIT: usize = 64 * 1024;
pub(crate) const SCRIPT_READ_BUDGET: usize = 8;

/// A whole shell script, or `None` when it is missing, unreadable, too large or not UTF-8.
pub(crate) fn read_script_body<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    word: &str,
    base: Option<&Path>,
) -> Result<Option<(PathBuf, String)>, CheckoutReadError> {
    let Some((path, body)) = reads.read_prefix(word, base, SCRIPT_BODY_LIMIT + 1)? else {
        return Ok(None);
    };
    if body.len() > SCRIPT_BODY_LIMIT {
        return Ok(None);
    }
    Ok(String::from_utf8(body).ok().map(|body| (path, body)))
}

/// The shells whose `-c` program or script operand the classifier follows.
pub(crate) const SHELLS: [&str; 5] = ["sh", "bash", "zsh", "dash", "ksh"];

/// How a shell invocation obtains its program (`shell_execution.py:127-138`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ShellExecution {
    pub(crate) command: Option<String>,
    pub(crate) script_file: bool,
    /// The word naming the file a shell reads its program from, when that file is known;
    /// a script file without one stays opaque.
    pub(crate) script_word: Option<String>,
    pub(crate) pipeline_subshell: bool,
    /// Under -n (noexec) a non-interactive shell parses its program and runs none of it.
    pub(crate) parse_only: bool,
    /// None preserves the inherited option; explicit -k/+k overrides it.
    pub(crate) keyword_mode: Option<bool>,
}

/// Decode a shell's `-c` argument or identify script execution.
///
/// A script operand names the file the shell reads its program from, never a
/// content-authoring path. A program read from stdin, or by `source` in the calling
/// shell, stays opaque. Option values and the positional parameters after `-c` are not
/// programs. `startup_unproven` is Python's `shell_startup_unproven` context value.
pub(crate) fn shell_execution(
    words: &[String],
    stdin: bool,
    startup_unproven: bool,
) -> Option<ShellExecution> {
    let words = unwrap(words, UnwrapOptions::default()).words;
    let name = shell_command_name(words.first()?);
    if matches!(name, "source" | ".") {
        return Some(ShellExecution {
            script_file: words.len() > 1,
            ..ShellExecution::default()
        });
    }
    if !SHELLS.contains(&name) {
        return None;
    }
    let bash_options = matches!(name, "bash" | "sh");
    let mut pipeline_subshell = bash_options && !startup_unproven;
    let next_is =
        |index: usize, value: &str| words.get(index + 1).is_some_and(|word| word == value);
    let mut index = 1;
    let mut stdin_program = false;
    let mut noexec = false;
    let mut interactive = false;
    let mut keyword_mode = None;
    while index < words.len() {
        let arg = words[index].as_str();
        if arg == "--" {
            index += 1;
            break;
        }
        if arg == "-" {
            index += 1;
            stdin_program |= index == words.len();
            break;
        }
        if !arg.starts_with(['-', '+']) {
            break;
        }
        let minus = arg.starts_with('-');
        let short = !arg.starts_with("--") && !arg.starts_with("++");
        let dashed = minus && !arg.starts_with("--");
        if arg == "--login" || (dashed && arg.contains('l')) {
            // Login startup may enable lastpipe before the command body runs.
            pipeline_subshell = false;
        }
        if short && arg[1..].contains('k') {
            keyword_mode = Some(minus);
        }
        if short && arg.contains('o') {
            noexec = noexec_after_option(minus, words.get(index + 1), noexec);
            if next_is(index, "keyword") {
                keyword_mode = Some(minus);
            }
        }
        if matches!(arg, "-o" | "+o" | "--rcfile" | "--init-file")
            || (bash_options && matches!(arg, "-O" | "+O"))
        {
            if arg == "-O" && next_is(index, "lastpipe") {
                pipeline_subshell = false;
            }
            index += 2;
            continue;
        }
        if short {
            // The last -n or +n wins; an interactive shell ignores -n.
            if arg.contains('n') {
                noexec = minus;
            }
            interactive |= minus && arg.contains('i');
        }
        if dashed {
            stdin_program = stdin_program || arg.contains('s');
        }
        if short && (arg.contains('o') || (bash_options && arg.contains('O'))) {
            if minus && arg.contains('O') && next_is(index, "lastpipe") {
                pipeline_subshell = false;
            }
            index += 2;
            continue;
        }
        if dashed && arg.contains('c') {
            let mut program = &words[(index + 1).min(words.len())..(index + 3).min(words.len())];
            if program.first().is_some_and(|word| word == "--") {
                program = &program[1..];
            }
            return Some(match program.first() {
                Some(command) => ShellExecution {
                    command: Some(command.clone()),
                    pipeline_subshell,
                    parse_only: noexec && !interactive,
                    keyword_mode,
                    ..ShellExecution::default()
                },
                None => ShellExecution::default(),
            });
        }
        index += 1;
    }
    let operand = index < words.len() && !stdin_program;
    Some(ShellExecution {
        command: None,
        script_file: stdin_program || index < words.len() || stdin,
        script_word: operand.then(|| words[index].clone()),
        pipeline_subshell,
        parse_only: noexec && !interactive && (operand || stdin_program || stdin),
        keyword_mode,
    })
}

/// Apply `-o`/`+o <name>` to noexec; zsh spells it `no_exec` or unsets `exec`.
fn noexec_after_option(minus: bool, value: Option<&String>, noexec: bool) -> bool {
    let name = value.map_or_else(String::new, |value| value.to_lowercase().replace('_', ""));
    match name.as_str() {
        "noexec" => minus,
        "exec" => !minus,
        _ => noexec,
    }
}
