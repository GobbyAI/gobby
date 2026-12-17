//! The shell subjects of a command, with every script its wrappers, Git and fed shells run
//! (`_approval_subjects`).

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::words::{WordSyntax, has_active, word_syntax};
use super::{Guarded, MAX_DEPTH, Unreadable, git, scanned, unwrapped};
use crate::normalize::command_match::subjects::{LanguageBodies, try_executable_command_subjects};
use crate::normalize::command_match::variables::Names;
use crate::normalize::command_match::{decoded_stages, fed, shell_input_scripts, wrapper_scripts};
use crate::normalize::compound::{command_substitution_bodies, shell_function_bodies};
use crate::normalize::launch::Reading;
use crate::normalize::pyre::py_strip;
use crate::normalize::shell::{ShellScan, ShellToken};
use crate::normalize::syntax::ShellText;

/// Interpreter flags that cannot load code. `PYTHONPATH` and similar can.
static PYTHON_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:PYTHONDONTWRITEBYTECODE|PYTHONUNBUFFERED|PYTHONUTF8)=[01]\z")
        .expect("python flag pattern")
});
/// A literal path in uv's environment selector. This does not verify the interpreter.
static UV_ENVIRONMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\AUV_PROJECT_ENVIRONMENT=[\p{L}\p{N}_./-]+\z").expect("uv environment pattern")
});
/// A script argument with no operator, redirection, quote, expansion, brace, glob or tilde.
static PLAIN_ARGUMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[\p{L}\p{N}_./@%+=:,-]+\z").expect("plain argument pattern"));
/// Interpreter options that take no value, so none can supply program text.
const PYTHON_STDIN_OPTIONS: [&str; 10] =
    ["-B", "-E", "-I", "-O", "-OO", "-P", "-q", "-s", "-S", "-u"];
/// The stand-in for a literal `eval`, which `unwrap` would rewrite as `sh -c`. The NUL cannot
/// be in a command name.
const EVAL: &str = "\0eval";

/// One subject and its scan.
pub(super) struct Subject {
    pub(super) text: String,
    pub(super) scan: ShellScan,
}

/// What the whole command sets up for each of its stages.
#[derive(Clone, Copy)]
pub(super) struct Setup {
    /// The setup invalidates what the guard assumes about ordinary command names.
    pub(super) strict: bool,
    /// The command sets Git configuration and runs Git.
    pub(super) git_configured: bool,
}

/// The subjects of `command` and its setup.
pub(super) fn collect(command: &str) -> Guarded<(Vec<Subject>, Setup)> {
    let bodies = if literal_language_heredoc(command, &scanned(command)?)? {
        LanguageBodies::Data
    } else {
        LanguageBodies::Subjects
    };
    let mut subjects = Vec::new();
    let mut strict = false;
    let mut seen: HashSet<String> = HashSet::new();
    let mut settings = Vec::new();
    let mut runs_git = false;
    let mut deepest = 0;
    let mut pending = vec![(command.to_owned(), 0)];
    loop {
        let Some((text, depth)) = pending.pop() else {
            // One subject can hold a setting and another run Git, so what the settings run is
            // known only once every subject is read. Those scripts can hold more of both.
            if runs_git {
                pending.extend(
                    git::environment_scripts(&settings)
                        .into_iter()
                        .filter(|script| !seen.contains(script))
                        .map(|script| (script, deepest + 1)),
                );
            }
            if pending.is_empty() {
                break;
            }
            continue;
        };
        if !seen.insert(text.clone()) {
            continue;
        }
        if depth > MAX_DEPTH {
            return Err(Unreadable);
        }
        deepest = deepest.max(depth);
        strict |= shell_setup(&text, &scanned(&text)?, &stages(&text))?;
        // A producer and the shell it feeds can land in different subjects.
        let mut scripts = fed::native_scripts(&text)?;
        for subject in try_executable_command_subjects(&text, bodies)? {
            let mut scan = scanned(&subject)?;
            let stages = stages(&subject);
            strict |= shell_setup(&subject, &scan, &stages)?;
            scripts.extend(wrapper_scripts(&stages, true));
            scripts.extend(git::shell_scripts(&stages));
            settings.extend(stages.iter().flat_map(|words| git::settings(words)));
            runs_git |= stages.iter().any(|words| git::runs_git(words));
            scripts.extend(shell_input_scripts(&subject, Reading::Native)?);
            let mut text = subject;
            // A substitution's body is a subject of its own, so its owner is read as one word.
            if text.contains("$(") || text.contains('`') {
                let (masked, _) = command_substitution_bodies(&text, &scan.spans, depth)?;
                if masked != text {
                    scan = scanned(&masked)?;
                    text = masked;
                }
            }
            subjects.push(Subject { text, scan });
        }
        pending.extend(scripts.into_iter().map(|script| (script, depth + 1)));
    }
    let git_configured = runs_git && git::sets_configuration(&settings);
    let setup = Setup {
        strict: strict || git_configured,
        git_configured,
    };
    Ok((subjects, setup))
}

fn stages(text: &str) -> Vec<Vec<String>> {
    decoded_stages(text, &Names::initial()).0
}

/// Whether the text defines functions, aliases or a startup file, or runs text the guard
/// cannot see, so that a known command name may run anything (`_shell_setup`).
fn shell_setup(text: &str, scan: &ShellScan, stages: &[Vec<String>]) -> Guarded<bool> {
    let functions = shell_function_bodies(text, scan)?;
    if functions.is_some_and(|(_, bodies)| !bodies.is_empty()) {
        return Ok(true);
    }
    let startup = |token: &ShellToken| {
        ["BASH_ENV=", "ENV="]
            .iter()
            .any(|name| token.value.starts_with(name))
    };
    if scan.tokens.iter().any(startup) {
        return Ok(true);
    }
    Ok(stages.iter().any(|words| {
        let marked: Vec<String> = words
            .iter()
            .map(|word| if word == "eval" { EVAL } else { word.as_str() }.to_owned())
            .collect();
        git::alias_stage(words)
            || unwrapped(&marked).first().is_some_and(|head| {
                matches!(
                    head.as_str(),
                    "alias" | "enable" | "hash" | "source" | "." | EVAL
                )
            })
    }))
}

/// Whether the whole command is one fully literal Python or Node invocation that reads its
/// program from one quoted heredoc (`_literal_language_heredoc`).
fn literal_language_heredoc(command: &str, scan: &ShellScan) -> Guarded<bool> {
    let [body] = scan.heredocs.as_slice() else {
        return Ok(false);
    };
    let text = ShellText::new(command);
    if !body.quoted || !body.terminated || !py_strip(text.slice(body.end, text.len())).is_empty() {
        return Ok(false);
    }
    let header: Vec<(&str, bool, &str)> = scan
        .tokens
        .iter()
        .zip(&scan.spans)
        .filter(|(_, span)| span.0 < body.start)
        .map(|(token, span)| {
            (
                token.value.as_str(),
                token.quoted,
                text.slice(span.0, span.1),
            )
        })
        .collect();
    let [
        argv @ ..,
        (opener, _, _),
        (delimiter, _, raw),
        (newline, _, _),
    ] = header.as_slice()
    else {
        return Ok(false);
    };
    if argv.is_empty()
        || *opener != "<<"
        || *newline != "\n"
        || ![format!("'{delimiter}'"), format!("\"{delimiter}\"")].contains(&(*raw).to_owned())
    {
        return Ok(false);
    }
    // Nothing but blanks may lie between the words, such as a comment.
    let mut cursor = 0;
    for &(start, end) in scan.spans.iter().filter(|span| span.0 < body.start) {
        if !py_strip(text.slice(cursor, start)).is_empty() {
            return Ok(false);
        }
        cursor = end;
    }
    if cursor != body.start {
        return Ok(false);
    }
    let mut argv = argv;
    if let [
        ("cd", _, head),
        (path, _, raw_path),
        ("&&", quoted, _),
        rest @ ..,
    ] = argv
    {
        if *quoted
            || path.is_empty()
            || path.starts_with('-')
            || *head != "cd"
            || word_syntax(raw_path)? != WordSyntax::Literal
            || has_active(raw_path, "*?[~")?
        {
            return Ok(false);
        }
        argv = rest;
    }
    if argv.iter().any(|(value, _, raw)| value != raw) {
        return Ok(false);
    }
    let words: Vec<&str> = argv.iter().map(|(value, _, _)| *value).collect();
    Ok(language_stdin_program(&words))
}

fn language_stdin_program(mut words: &[&str]) -> bool {
    let mut uv_environment = false;
    while let [word, rest @ ..] = words {
        if UV_ENVIRONMENT.is_match(word) {
            uv_environment = true;
        } else if !PYTHON_FLAG.is_match(word) {
            break;
        }
        words = rest;
    }
    match words {
        ["uv", "run", "--no-sync", rest @ ..] | ["uv", "run", rest @ ..] => {
            python_stdin_program(rest)
        }
        _ if uv_environment => false,
        ["node" | "nodejs", options @ ..] => options
            .iter()
            .all(|word| matches!(*word, "--input-type=module" | "--input-type=commonjs")),
        _ => python_stdin_program(words),
    }
}

/// Python reading its program from stdin: flags without values, then `-` and literal
/// arguments.
fn python_stdin_program(words: &[&str]) -> bool {
    let ["python" | "python3", rest @ ..] = words else {
        return false;
    };
    let options = rest
        .iter()
        .take_while(|word| PYTHON_STDIN_OPTIONS.contains(word))
        .count();
    match &rest[options..] {
        [] => true,
        ["-", arguments @ ..] => arguments.iter().all(|word| PLAIN_ARGUMENT.is_match(word)),
        _ => false,
    }
}
