//! Wrapper detection for validation commands: which shell forms can obscure a run's exit
//! status, so its outcome cannot be credited.
//!
//! Ports `gobby.tasks.transcript_outcomes` (transcript_outcomes.py:58-201).

use std::sync::LazyLock;

use gobby_runtime::classifier::shlex::ParsedShellCommand;
use gobby_runtime::classifier::{ValidationDetectionConfig, classify_validation_command};
use gobby_runtime::pystr::strip;
use regex::Regex;

use super::launchers::{
    SHELL_COMMAND_WRAPPERS, basename, env_assignment_prefix, first_executable,
    normalize_validation_evidence_command, parse_validation_shell,
};

const NODE_WRAPPERS: [&str; 2] = ["node", "nodejs"];

static PYTHON_EXECUTABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:python|cpython|pypy|graalpy|pyodide)(?:\d+(?:\.\d+)*)?t?(?:@(?s:.)+)?\z")
        .expect("python executable pattern compiles")
});

static SCRIPT_EXECUTABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:perl|ruby)(?:\d+(?:\.\d+)*)?\z").expect("script executable pattern compiles")
});

/// `ValidationCommandEquivalence` (transcript_outcomes.py:58-64): the criteria-matching
/// view of one verbatim validation command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationCommandEquivalence {
    /// The command with exit-preserving prefixes removed; `None` when wrapped.
    pub core_command: Option<String>,
    /// A wrapper can obscure the command's exit status.
    pub wrapped: bool,
    /// The wrapper's reason, as Python spells it.
    pub wrapper_reason: Option<String>,
}

/// `classify_validation_command_equivalence` (transcript_outcomes.py:67-73): strip approved
/// prefixes and reject wrappers that can obscure exit status.
pub fn classify_validation_command_equivalence(command: &str) -> ValidationCommandEquivalence {
    let core_command = normalize_validation_evidence_command(command, None);
    match wrapper_reason(&core_command) {
        Some(reason) => ValidationCommandEquivalence {
            core_command: None,
            wrapped: true,
            wrapper_reason: Some(reason),
        },
        None => ValidationCommandEquivalence {
            core_command: Some(core_command),
            wrapped: false,
            wrapper_reason: None,
        },
    }
}

/// `wrapped_validation_command` (transcript_outcomes.py:76-96): name the wrapper that would
/// void reliable outcome attribution for a validation run.
///
/// `None` when the run is credited as it stands, or when the command runs nothing the
/// matcher recognizes as validation. `config` is the project's resolved validation detection
/// config; `None` means the defaults, which is what Python resolves without project
/// overrides. The matcher is consulted only once a wrapper is present.
pub fn wrapped_validation_command(
    command: &str,
    config: Option<&ValidationDetectionConfig>,
) -> Option<String> {
    if strip(command).is_empty() {
        return None;
    }
    let core = normalize_validation_evidence_command(command, None);
    let reason = wrapper_reason(&core)?;
    classify_validation_command(&core, config).map(|_| reason)
}

/// `_wrapper_reason` (transcript_outcomes.py:103-128).
pub fn wrapper_reason(command: &str) -> Option<String> {
    let stripped = strip(command);
    if stripped.starts_with('(') && stripped.ends_with(')') {
        return Some("subshell wrapper".to_owned());
    }
    if stripped.starts_with("js_repl(") {
        return Some("js_repl wrapper".to_owned());
    }
    let parsed = parse_validation_shell(stripped);
    let has = |wanted: &[&str]| {
        parsed
            .operators
            .iter()
            .any(|operator| wanted.contains(&operator.as_str()))
    };
    if has(&["|", "|&"]) {
        return Some("pipeline".to_owned());
    }
    if let Some(trailing) = trailing_output_command(&parsed) {
        return Some(format!("trailing {trailing}"));
    }
    if has(&["||"]) {
        return Some("fallback".to_owned());
    }
    if has(&["&"]) {
        return Some("backgrounding".to_owned());
    }
    if has(&[";", "\n"]) {
        return Some("command sequence".to_owned());
    }
    if parsed.segments.is_empty() || parsed.segments.len() != parsed.operators.len() + 1 {
        return Some("unsupported shell structure".to_owned());
    }
    parsed.segments.iter().find_map(|segment| {
        executable_wrapper_reason(&ParsedShellCommand {
            segments: vec![segment.clone()],
            ..ParsedShellCommand::default()
        })
    })
}

/// `_executable_wrapper_reason` (transcript_outcomes.py:131-151).
fn executable_wrapper_reason(parsed: &ParsedShellCommand) -> Option<String> {
    let Some((executable, arguments)) = first_executable(parsed, None) else {
        return Some("ambiguous launcher".to_owned());
    };
    if executable.starts_with('!') {
        return Some("shell negation".to_owned());
    }
    if executable == "nohup" {
        return Some("nohup wrapper".to_owned());
    }
    if SHELL_COMMAND_WRAPPERS.contains(&executable.as_str())
        && arguments
            .first()
            .is_none_or(|first| first.starts_with('-') || first.starts_with('+'))
    {
        return Some("subshell wrapper".to_owned());
    }
    if executable == "js_repl" {
        return Some("js_repl wrapper".to_owned());
    }
    if NODE_WRAPPERS.contains(&executable.as_str()) {
        return Some("node wrapper".to_owned());
    }
    if SCRIPT_EXECUTABLE.is_match(&executable)
        && arguments.first().is_none_or(|first| first.starts_with('-'))
    {
        return Some(format!("{executable} interpreter wrapper"));
    }
    if PYTHON_EXECUTABLE.is_match(&executable) {
        return python_wrapper_reason(&arguments).map(str::to_owned);
    }
    None
}

/// `_python_wrapper_reason` (transcript_outcomes.py:154-185): credit only proven
/// module/script runs; unknown options fail closed.
fn python_wrapper_reason(arguments: &[String]) -> Option<&'static str> {
    const AMBIGUOUS: &str = "ambiguous python execution";
    let mut options = arguments.iter();
    while let Some(argument) = options.next() {
        if argument == "--" {
            let script = options.next().map_or("", String::as_str);
            return if !script.is_empty() && script != "-" {
                None
            } else {
                Some(AMBIGUOUS)
            };
        }
        if argument == "-" || argument.is_empty() {
            return Some(AMBIGUOUS);
        }
        if !argument.starts_with('-') {
            return None; // Everything after the script path is script data.
        }
        if argument == "--check-hash-based-pycs" {
            if options.next().is_none() {
                return Some(AMBIGUOUS);
            }
            continue;
        }
        // CPython scans combined short options. W/X consume the token suffix, or the next
        // argument when no suffix remains; their operands are data.
        let short_options: Vec<char> = argument.chars().skip(1).collect();
        for (index, option) in short_options.iter().copied().enumerate() {
            if option == 'c' {
                return Some("python inline wrapper");
            }
            if option == 'm' {
                let suffix = short_options.get(index + 1..).unwrap_or_default();
                let has_module =
                    !suffix.is_empty() || options.next().is_some_and(|m| !m.is_empty());
                return if has_module { None } else { Some(AMBIGUOUS) };
            }
            if option == 'W' || option == 'X' {
                if index == short_options.len() - 1 && options.next().is_none() {
                    return Some(AMBIGUOUS);
                }
                break;
            }
            if !"bBdEiIOPqRsStuvx".contains(option) {
                return Some("unsupported python option");
            }
        }
    }
    Some(AMBIGUOUS)
}

/// `_trailing_output_command` (transcript_outcomes.py:188-201): the `echo`/`printf` that a
/// final `;` or `&&` appends after the command.
fn trailing_output_command(parsed: &ParsedShellCommand) -> Option<&'static str> {
    if !parsed
        .operators
        .last()
        .is_some_and(|operator| operator == ";" || operator == "&&")
    {
        return None;
    }
    let segment = parsed
        .segments
        .last()
        .filter(|segment| !segment.is_empty())?;
    let executable = segment.iter().find(|token| !env_assignment_prefix(token))?;
    match basename(executable) {
        "echo" => Some("echo"),
        "printf" => Some("printf"),
        _ => None,
    }
}
