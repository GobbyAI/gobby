//! Program argv for `uv run`, `uvx` and language interpreter stages, as
//! `src/gobby/workflows/engine/command_matching_uv.py` reads them.

use std::sync::LazyLock;

use regex::Regex;

use crate::normalize::commands::shell_command_name;
use crate::normalize::launch::python_program;
use crate::normalize::words::{UnwrapOptions, option_word_count, unwrap};

/// uv 0.12 global options, accepted before the subcommand and after it.
const GLOBAL_VALUE_OPTIONS: &[&str] = &[
    "--cache-dir",
    "--color",
    "--allow-insecure-host",
    "--directory",
    "--project",
    "--config-file",
    "--python-preference",
    "--preview-features",
    "--python-fetch",
];
/// Value options both `uv run --help` and `uvx --help` list, beside the global ones.
const SHARED_VALUE_OPTIONS: &[&str] = &[
    "-w",
    "--with",
    "--with-editable",
    "--with-requirements",
    "--env-file",
    "--python-platform",
    "--index",
    "--default-index",
    "-i",
    "--index-url",
    "--extra-index-url",
    "-f",
    "--find-links",
    "--index-strategy",
    "--keyring-provider",
    "-P",
    "--upgrade-package",
    "--upgrade-group",
    "--resolution",
    "--prerelease",
    "--prerelease-package",
    "--fork-strategy",
    "--exclude-newer",
    "--exclude-newer-package",
    "--no-sources-package",
    "--reinstall-package",
    "--link-mode",
    "-C",
    "--config-setting",
    "--config-settings-package",
    "--no-build-isolation-package",
    "--no-build-package",
    "--no-binary-package",
    "--refresh-package",
    "-p",
    "--python",
];
/// Value options only `uv run --help` lists.
const RUN_ONLY_VALUE_OPTIONS: &[&str] = &[
    "--extra",
    "--no-extra",
    "--group",
    "--no-group",
    "--only-group",
    "--no-editable-package",
    "--package",
];
/// Value options only `uvx --help` (alias `uv tool run`) lists.
const TOOL_RUN_ONLY_VALUE_OPTIONS: &[&str] = &[
    "--from",
    "-c",
    "--constraints",
    "-b",
    "--build-constraints",
    "--overrides",
    "--torch-backend",
];

static RUN_VALUE_OPTIONS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    [
        GLOBAL_VALUE_OPTIONS,
        SHARED_VALUE_OPTIONS,
        RUN_ONLY_VALUE_OPTIONS,
    ]
    .concat()
});
static TOOL_RUN_VALUE_OPTIONS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    [
        GLOBAL_VALUE_OPTIONS,
        SHARED_VALUE_OPTIONS,
        TOOL_RUN_ONLY_VALUE_OPTIONS,
    ]
    .concat()
});
/// A tool command may carry its package's version or extras (`ruff@0.6`, `ruff==0.6`).
pub(crate) static TOOL_SPEC_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)[@\[<>=!~].*").expect("tool spec suffix pattern"));

/// The argvs `uv run`, `uv tool run` or `uvx` executes; `None` for other commands.
///
/// `uv run -m X args` runs module X as `python -m X args` would, so it yields both readings.
pub(super) fn uv_run_argvs(name: &str, args: &[String]) -> Option<Vec<Vec<String>>> {
    if name == "uvx" {
        return Some(vec![tool_argv(after_options(
            args,
            &TOOL_RUN_VALUE_OPTIONS,
            false,
        ))]);
    }
    if name != "uv" {
        return None;
    }
    let subcommand = after_options(args, GLOBAL_VALUE_OPTIONS, false);
    match subcommand.first().map(String::as_str) {
        Some("run") => {
            let argv = after_options(&subcommand[1..], &RUN_VALUE_OPTIONS, false);
            let options = &subcommand[1..subcommand.len() - argv.len()];
            if !argv.is_empty() && options.iter().any(|option| selects_module(option)) {
                let module = ["python", "-m"]
                    .into_iter()
                    .map(str::to_owned)
                    .chain(argv.iter().cloned())
                    .collect();
                return Some(vec![argv.to_vec(), module]);
            }
            Some(vec![argv.to_vec()])
        }
        Some("tool") => {
            let tool = after_options(&subcommand[1..], GLOBAL_VALUE_OPTIONS, false);
            if matches!(tool.first().map(String::as_str), Some("run" | "uvx")) {
                return Some(vec![tool_argv(after_options(
                    &tool[1..],
                    &TOOL_RUN_VALUE_OPTIONS,
                    false,
                ))]);
            }
            None
        }
        _ => None,
    }
}

/// Whether a `uv run` option is `-m`, alone or in a short cluster (`-qm`).
fn selects_module(option: &str) -> bool {
    if option == "--module" {
        return true;
    }
    if option.starts_with("--") || !option.starts_with('-') {
        return false;
    }
    for letter in option.chars().skip(1) {
        if letter == 'm' {
            return true;
        }
        // A value option takes the rest of the cluster as its value.
        if RUN_VALUE_OPTIONS.contains(&format!("-{letter}").as_str()) {
            return false;
        }
    }
    false
}

/// Drop a package spec suffix from the tool command uv runs.
fn tool_argv(words: &[String]) -> Vec<String> {
    let mut argv = words.to_vec();
    if let Some(first) = argv.first_mut() {
        *first = TOOL_SPEC_SUFFIX.replace_all(first, "").into_owned();
    }
    argv
}

/// Drop leading options (and a value option's operand) through `--`.
pub(super) fn after_options<'a>(
    words: &'a [String],
    value_options: &[&str],
    infer_long_options: bool,
) -> &'a [String] {
    let mut index = 0;
    while index < words.len() && words[index].starts_with('-') {
        if words[index] == "--" {
            return &words[index + 1..];
        }
        index += option_word_count(&words[index], value_options, infer_long_options, &[]);
    }
    &words[index.min(words.len())..]
}

/// Recognize literal Node stdin modes; scripts, preloads and unknown flags stay strict.
fn node_stdin_program(argv: &[String]) -> bool {
    if !argv
        .first()
        .is_some_and(|word| matches!(shell_command_name(word), "node" | "nodejs"))
    {
        return false;
    }
    let mut args = &argv[1..];
    match args.first().map(String::as_str) {
        Some("--input-type") => {
            if !args
                .get(1)
                .is_some_and(|kind| matches!(kind.as_str(), "module" | "commonjs"))
            {
                return false;
            }
            args = &args[2..];
        }
        Some("--input-type=module" | "--input-type=commonjs") => args = &args[1..],
        _ => {}
    }
    if args.first().is_some_and(|word| word == "--") {
        args = &args[1..];
    }
    args.is_empty() || (args.len() == 1 && args[0] == "-")
}

/// Whether Python or Node consumes stdin as language source, including through `uv run`.
pub(super) fn language_stage(words: &[String]) -> bool {
    let unwrapped = unwrap(words, UnwrapOptions::default()).words;
    let argvs = unwrapped
        .first()
        .and_then(|first| uv_run_argvs(shell_command_name(first), &unwrapped[1..]));
    // Python's `argvs or [unwrapped]`: an empty list falls back too.
    let programs = match argvs {
        Some(argvs) if !argvs.is_empty() => argvs,
        _ => vec![unwrapped],
    };
    programs
        .iter()
        .filter(|argv| !argv.is_empty())
        .any(|argv| python_program(argv).stdin)
        || programs.iter().all(|argv| node_stdin_program(argv))
}
