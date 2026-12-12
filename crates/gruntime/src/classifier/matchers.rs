//! The classifier's product-default data: built-in matchers, default wrapper rules,
//! default recognized wrappers and the launcher grammars.
//!
//! `builtin_matchers.json` is `gobby.config.validation_matchers.builtin_validation_matchers()`
//! dumped row by row as `{"matcher": <model_dump()>}`. A row whose arguments follow a
//! tool-specific grammar names it in `argument_grammar`, so no code dispatches on a
//! matcher id. The classifier vectors pin the table against Python.

use std::sync::OnceLock;

use serde::Deserialize;

use super::{ValidationCommandMatcher, ValidationCommandWrapper, WrapperKind};

/// The argument grammar a matcher applies after its prefix.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ArgumentGrammar {
    /// Only the matcher's declared argument lists apply.
    #[default]
    Declared,
    /// Credit only environment audits: any project path or non-checking option refuses.
    PipAudit,
}

/// One built-in matcher row.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BuiltinMatcher {
    pub(super) matcher: ValidationCommandMatcher,
    #[serde(default)]
    pub(super) argument_grammar: ArgumentGrammar,
}

/// The built-in matchers, in Python's order.
pub(super) fn builtin_matchers() -> &'static [BuiltinMatcher] {
    static TABLE: OnceLock<Vec<BuiltinMatcher>> = OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str(include_str!("builtin_matchers.json"))
            .expect("the compiled-in built-in matcher table parses")
    })
}

/// How a delimiter wrapper finds the command it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommandGrammar {
    /// The command follows the wrapper's delimiter word.
    Declared,
    /// `nice` with or without its priority option and `--`.
    Nice,
    /// `env` with its exit-preserving options and assignments.
    Env,
}

/// One wrapper rule with the grammar its command follows.
pub(super) struct WrapperRule {
    pub(super) wrapper: ValidationCommandWrapper,
    pub(super) grammar: CommandGrammar,
}

/// uv options that consume the next word; uv's global options may sit before `run`.
pub(super) const UV_RUN_OPTIONS_WITH_VALUES: &[&str] = &[
    "--allow-insecure-host",
    "--cache-dir",
    "--color",
    "--config-file",
    "--config-setting",
    "--directory",
    "--env-file",
    "--extra",
    "--group",
    "--package",
    "--project",
    "--python",
    "--python-preference",
    "--with",
    "--with-editable",
    "--with-requirements",
    "--link-mode",
    "--prerelease",
    "--exclude-newer",
    "--no-binary-package",
    "--resolution",
    "-C",
    "-p",
    "-w",
];

const NPX_OPTIONS_WITH_VALUES: &[&str] = &["--package", "-p", "--call", "-c", "--workspace", "-w"];

/// The recognized wrappers of the default configuration.
pub(super) const DEFAULT_RECOGNIZED_WRAPPERS: &[&str] = &[
    "uv run",
    "rtk",
    "poetry run",
    "pipenv run",
    "pdm run",
    "hatch run",
    "rye run",
    "bundle exec",
    "npx",
    "npm exec",
    "pnpm exec",
    "yarn exec",
    "bunx",
];

fn rule(
    id: &str,
    label: &str,
    kind: WrapperKind,
    prefixes: &[&str],
    strip_options_with_values: &[&str],
    grammar: CommandGrammar,
) -> WrapperRule {
    WrapperRule {
        wrapper: ValidationCommandWrapper {
            id: id.to_owned(),
            label: label.to_owned(),
            prefixes: prefixes.iter().map(|p| (*p).to_owned()).collect(),
            kind,
            delimiter: "--".to_owned(),
            strip_options_with_values: strip_options_with_values
                .iter()
                .map(|o| (*o).to_owned())
                .collect(),
        },
        grammar,
    }
}

/// The default wrapper rules, applied before a configuration's own.
pub(super) fn default_wrapper_rules() -> &'static [WrapperRule] {
    use CommandGrammar::{Declared, Env, Nice};
    use WrapperKind::{CommandString, Delimiter, Prefix};
    static RULES: OnceLock<Vec<WrapperRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let uv = UV_RUN_OPTIONS_WITH_VALUES;
        let npx = NPX_OPTIONS_WITH_VALUES;
        vec![
            rule("uv-run", "uv run", Prefix, &["uv run"], uv, Declared),
            rule(
                "rtk",
                "rtk",
                Prefix,
                &["rtk proxy", "rtk bypass", "rtk"],
                &[],
                Declared,
            ),
            rule(
                "poetry-run",
                "poetry run",
                Prefix,
                &["poetry run"],
                &[],
                Declared,
            ),
            rule("pdm-run", "pdm run", Prefix, &["pdm run"], &[], Declared),
            rule(
                "pipenv-run",
                "pipenv run",
                Prefix,
                &["pipenv run"],
                &[],
                Declared,
            ),
            rule(
                "bundle-exec",
                "bundle exec",
                Prefix,
                &["bundle exec"],
                &[],
                Declared,
            ),
            rule(
                "pnpm-exec",
                "pnpm exec",
                Prefix,
                &["pnpm exec"],
                &[],
                Declared,
            ),
            rule("npx", "npx", Prefix, &["npx"], npx, Declared),
            // npx is npm exec's alias, so the two take the same options.
            rule("npm-exec", "npm exec", Prefix, &["npm exec"], npx, Declared),
            rule("bunx", "bunx", Prefix, &["bunx"], &[], Declared),
            rule("timeout", "timeout", Delimiter, &["timeout"], &[], Declared),
            rule("env", "env", Delimiter, &["env"], &[], Env),
            rule("command", "command", Delimiter, &["command"], &[], Declared),
            rule("nice", "nice", Delimiter, &["nice"], &[], Nice),
            rule(
                "rust-token-killer",
                "rust-token-killer",
                Delimiter,
                &["rust-token-killer"],
                &[],
                Declared,
            ),
            rule(
                "rust-token-killer-command-string",
                "rust-token-killer command string",
                CommandString,
                &["rust-token-killer --"],
                &[],
                Declared,
            ),
            rule(
                "bash-c",
                "bash -c",
                CommandString,
                &["bash -c"],
                &[],
                Declared,
            ),
            rule(
                "bash-lc",
                "bash -lc",
                CommandString,
                &["bash -lc"],
                &[],
                Declared,
            ),
            rule("sh-c", "sh -c", CommandString, &["sh -c"], &[], Declared),
            rule("zsh-c", "zsh -c", CommandString, &["zsh -c"], &[], Declared),
            rule(
                "fish-c",
                "fish -c",
                CommandString,
                &["fish -c"],
                &[],
                Declared,
            ),
        ]
    })
}

/// A validation launcher: a command that runs the rest of its words as a command.
pub(super) struct Launcher {
    pub(super) head: &'static str,
    /// Options that take no value.
    pub(super) flags: &'static [&'static str],
    /// The launcher's exit status is the command's only with a wait flag.
    pub(super) waits_only_with_flag: bool,
    /// The launcher takes I/O-priority class and level options.
    pub(super) priority_options: bool,
}

/// The launchers whose command-executing grammar is supported.
pub(super) const LAUNCHERS: &[Launcher] = &[
    Launcher {
        head: "setsid",
        flags: &["-w", "--wait", "-c", "--ctty"],
        waits_only_with_flag: true,
        priority_options: false,
    },
    Launcher {
        head: "ionice",
        flags: &["-t", "--ignore"],
        waits_only_with_flag: false,
        priority_options: true,
    },
    Launcher {
        head: "unbuffer",
        flags: &[],
        waits_only_with_flag: false,
        priority_options: false,
    },
    Launcher {
        head: "chronic",
        flags: &["-v"],
        waits_only_with_flag: false,
        priority_options: false,
    },
    Launcher {
        head: "arch",
        flags: &["-arm64", "-arm64e", "-x86_64", "-x86_64h", "-i386"],
        waits_only_with_flag: false,
        priority_options: false,
    },
];
