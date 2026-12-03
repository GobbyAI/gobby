//! `gruntime::classifier` matches Python's validation classifier for every vector
//! `tests/config/generate_classifier_vectors.py` recorded, and lexes the commands
//! Python's lexer misreads as a shell reads them: a redirection or operator before a
//! newline, a blank line, a backslash-newline continuation and a quoted operator.

use anyhow::{Context, Result, ensure};
use gobby_runtime::classifier::shlex::{
    ParsedShellCommand, has_shell_expansion, parse_shell_command, safe_split,
    shell_command_segments, split,
};
use gobby_runtime::classifier::{
    ValidationCommandMatch, ValidationDetectionConfig, classify_validation_command,
    classify_validation_segments, unwrap_env_tokens, unwrap_validation_launcher_tokens,
};
use serde::Deserialize;

const VECTORS: &str = include_str!("fixtures/classifier_vectors.json");

#[derive(Deserialize)]
struct Vectors {
    classify: Vec<ClassifyCase>,
    parse: Vec<ParseCase>,
    safe_split: Vec<SafeSplitCase>,
    unwrap_env: Vec<EnvCase>,
    unwrap_launcher: Vec<LauncherCase>,
}

/// `matches` and `parsed` carry the native expectation. Python's own answer differs
/// only where `python_known_bad` is set, and is kept beside it for the record.
#[derive(Deserialize)]
struct ClassifyCase {
    input: String,
    config: Option<ValidationDetectionConfig>,
    matches: Vec<ValidationCommandMatch>,
    #[serde(default)]
    python_known_bad: bool,
    python_matches: Option<Vec<ValidationCommandMatch>>,
}

#[derive(Deserialize)]
struct ParseCase {
    input: String,
    parsed: ParsedShellCommand,
    #[serde(default)]
    python_known_bad: bool,
    python_parsed: Option<ParsedShellCommand>,
}

#[derive(Deserialize)]
struct SafeSplitCase {
    input: String,
    tokens: Vec<String>,
}

#[derive(Deserialize)]
struct EnvCase {
    tokens: Vec<String>,
    result: Option<Vec<String>>,
    directories: Vec<String>,
}

#[derive(Deserialize)]
struct LauncherCase {
    tokens: Vec<String>,
    result: Option<Vec<String>>,
}

fn vectors() -> Result<Vectors> {
    let vectors: Vectors =
        serde_json::from_str(VECTORS).context("classifier vectors must parse")?;
    ensure!(
        !vectors.classify.is_empty()
            && !vectors.parse.is_empty()
            && !vectors.safe_split.is_empty()
            && !vectors.unwrap_env.is_empty()
            && !vectors.unwrap_launcher.is_empty(),
        "classifier vectors must be generated from Python"
    );
    for case in &vectors.classify {
        ensure!(
            case.python_known_bad == case.python_matches.is_some(),
            "classify vector {:?} carries Python's answer exactly when it is known-bad",
            case.input
        );
    }
    for case in &vectors.parse {
        ensure!(
            case.python_known_bad == case.python_parsed.is_some(),
            "parse vector {:?} carries Python's answer exactly when it is known-bad",
            case.input
        );
    }
    Ok(vectors)
}

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

#[test]
fn matches_python_vectors() -> Result<()> {
    let vectors = vectors()?;
    ensure!(
        vectors.classify.iter().any(|case| case.config.is_some())
            && vectors.classify.iter().any(|case| !case.matches.is_empty())
            && vectors.parse.iter().any(|case| case.python_known_bad),
        "the vectors must cover configured, matching and known-bad cases"
    );
    for case in &vectors.parse {
        assert_eq!(
            parse_shell_command(&case.input),
            case.parsed,
            "parse vector {:?}",
            case.input
        );
        assert_eq!(
            shell_command_segments(&case.input),
            case.parsed.segments,
            "segments vector {:?}",
            case.input
        );
        assert_eq!(
            has_shell_expansion(&case.input),
            case.parsed.expanded,
            "expansion vector {:?}",
            case.input
        );
    }
    for case in &vectors.classify {
        let config = case.config.as_ref();
        assert_eq!(
            classify_validation_segments(&case.input, config),
            case.matches,
            "classify vector {:?} with config {:?}",
            case.input,
            case.config
        );
        assert_eq!(
            classify_validation_command(&case.input, config),
            case.matches.first().cloned(),
            "first-match vector {:?} with config {:?}",
            case.input,
            case.config
        );
    }
    for case in &vectors.safe_split {
        assert_eq!(
            safe_split(&case.input),
            case.tokens,
            "safe_split vector {:?}",
            case.input
        );
    }
    for case in &vectors.unwrap_env {
        let mut directories = Vec::new();
        assert_eq!(
            unwrap_env_tokens(&case.tokens, Some(&mut directories)),
            case.result,
            "unwrap_env vector {:?}",
            case.tokens
        );
        assert_eq!(
            directories, case.directories,
            "unwrap_env directories for {:?}",
            case.tokens
        );
        assert_eq!(
            unwrap_env_tokens(&case.tokens, None),
            case.result,
            "unwrap_env vector {:?} without directories",
            case.tokens
        );
    }
    for case in &vectors.unwrap_launcher {
        assert_eq!(
            unwrap_validation_launcher_tokens(&case.tokens),
            case.result,
            "unwrap_launcher vector {:?}",
            case.tokens
        );
    }
    Ok(())
}

#[test]
fn newline_after_redirection_keeps_next_command() {
    for command in ["pytest >\nrm -rf x", "pytest > \nrm -rf x"] {
        assert_eq!(
            parse_shell_command(command),
            ParsedShellCommand {
                segments: vec![strings(&["pytest"]), strings(&["rm", "-rf", "x"])],
                operators: strings(&["\n"]),
                redirected: true,
                expanded: false,
                commented: false,
            },
            "{command:?} keeps the command after the newline"
        );
        let matches = classify_validation_segments(command, None);
        assert_eq!(matches.len(), 1, "{command:?} has one validation segment");
        let only = &matches[0];
        assert_eq!(only.normalized_argv, strings(&["pytest"]), "{command:?}");
        assert_eq!(only.segment_index, 0, "{command:?}");
        assert_eq!(only.segment_count, 2, "{command:?} is compound");
        assert_eq!(only.shell_operators, strings(&["\n"]), "{command:?}");
        assert_eq!(only.command, command);
    }
    assert_eq!(
        shell_command_segments("pytest 2>\nrm x"),
        vec![strings(&["pytest"]), strings(&["rm", "x"])],
        "a numbered redirection before a newline keeps the next command"
    );
}

#[test]
fn continuation_lines_and_quoted_operators_read_as_a_shell_reads_them() {
    let pytest_then_rm = || vec![strings(&["pytest"]), strings(&["rm", "-rf", "x"])];
    // (command, its segments, the argv of each validation command it runs)
    for (command, segments, validated) in [
        // A backslash-newline joins lines, so the word after it is the redirection
        // target or an argument of the same command, never a command of its own.
        (
            "echo ok > \\\n pytest",
            vec![strings(&["echo", "ok"])],
            vec![],
        ),
        (
            "echo ok >\\\n pytest",
            vec![strings(&["echo", "ok"])],
            vec![],
        ),
        (
            "echo ok < \\\n pytest",
            vec![strings(&["echo", "ok"])],
            vec![],
        ),
        (
            "echo ok \\\n pytest",
            vec![strings(&["echo", "ok", "pytest"])],
            vec![],
        ),
        ("a\\\nb", vec![strings(&["ab"])], vec![]),
        ("echo ok \\\n", vec![strings(&["echo", "ok"])], vec![]),
        // Each newline is its own operator, after `&` and on a blank line alike, so
        // `rm` is never folded into the pytest segment.
        (
            "pytest &\nrm -rf x",
            pytest_then_rm(),
            vec![strings(&["pytest"])],
        ),
        (
            "pytest >\n\nrm -rf x",
            pytest_then_rm(),
            vec![strings(&["pytest"])],
        ),
        // A quoted operator is an ordinary word.
        (
            "echo '&&' pytest",
            vec![strings(&["echo", "&&", "pytest"])],
            vec![],
        ),
        (
            "echo \"\n\" pytest",
            vec![strings(&["echo", "\n", "pytest"])],
            vec![],
        ),
    ] {
        assert_eq!(shell_command_segments(command), segments, "{command:?}");
        let argvs: Vec<Vec<String>> = classify_validation_segments(command, None)
            .into_iter()
            .map(|found| found.normalized_argv)
            .collect();
        assert_eq!(argvs, validated, "{command:?} validation commands");
    }
    assert_eq!(
        parse_shell_command("pytest \\"),
        ParsedShellCommand::default(),
        "a trailing escape is still refused"
    );
    assert_eq!(
        split("a\\\nb"),
        Ok(strings(&["a\nb"])),
        "shlex.split keeps CPython's escaped newline"
    );
}
