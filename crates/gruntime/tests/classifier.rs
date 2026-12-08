//! `gruntime::classifier` matches Python's validation classifier for every vector
//! `tests/config/generate_classifier_vectors.py` recorded, except that a redirection
//! right before a newline keeps the next command where Python loses it, and the
//! configurations under `accepted_only_by_python` are refused. A configuration on which
//! Python raises has no vector and is tested here.

use anyhow::{Context, Result, ensure};
use gobby_runtime::classifier::shlex::{
    ParsedShellCommand, has_shell_expansion, parse_shell_command, safe_split,
    shell_command_segments,
};
use gobby_runtime::classifier::{
    ValidationCommandMatch, ValidationDetectionConfig, classify_validation_command,
    classify_validation_segments, unwrap_env_tokens, unwrap_validation_launcher_tokens,
};
use serde::Deserialize;
use serde_json::{Value, json};

const VECTORS: &str = include_str!("fixtures/classifier_vectors.json");

#[derive(Deserialize)]
struct Vectors {
    classify: Vec<ClassifyCase>,
    parse: Vec<ParseCase>,
    python_config: PythonConfig,
    python_lexing: PythonLexing,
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

/// Commands whose Python tokens lose quoting, escaping or newline runs, by topic.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PythonLexing {
    backslash_newline: Vec<LexingCase>,
    escaped_operators: Vec<LexingCase>,
    newline_runs: Vec<LexingCase>,
    operator_after_redirection: Vec<LexingCase>,
    newline_after_redirection: Vec<LexingCase>,
    quoted_operators: Vec<LexingCase>,
}

#[derive(Deserialize)]
struct LexingCase {
    input: String,
    matches: Vec<ValidationCommandMatch>,
    parsed: ParsedShellCommand,
}

#[derive(Deserialize)]
struct PythonConfig {
    accepted: Vec<AcceptedConfig>,
    accepted_only_by_python: Vec<AcceptedConfig>,
    mistyped: Vec<MistypedConfig>,
    refused: Vec<RefusedConfig>,
    trimmed: Vec<TrimmedConfig>,
}

/// `config` is JSON text, which may repeat a key; `normalized` is Python's dump of it.
#[derive(Deserialize)]
struct AcceptedConfig {
    config: String,
    normalized: String,
}

/// `field` is the field Python's first error names, empty for the configuration itself.
#[derive(Deserialize)]
struct MistypedConfig {
    config: String,
    field: String,
}

#[derive(Deserialize)]
struct RefusedConfig {
    config: Value,
    reason: String,
}

/// `normalized` is Python's dump of the validated `config`.
#[derive(Deserialize)]
struct TrimmedConfig {
    config: Value,
    input: String,
    matches: Vec<ValidationCommandMatch>,
    normalized: Value,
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

/// The differences from Python over `cases`, one line each.
fn lexing_differences(cases: &[LexingCase]) -> Vec<String> {
    let mut differences = Vec::new();
    for case in cases {
        let parsed = parse_shell_command(&case.input);
        if parsed != case.parsed {
            differences.push(format!(
                "parse {:?}: native {:?} {:?}, Python {:?} {:?}",
                case.input,
                parsed.segments,
                parsed.operators,
                case.parsed.segments,
                case.parsed.operators
            ));
        }
        let matches = classify_validation_segments(&case.input, None);
        if matches != case.matches {
            differences.push(format!(
                "classify {:?}: native {:?}, Python {:?}",
                case.input,
                argvs(&matches),
                argvs(&case.matches)
            ));
        }
    }
    differences
}

fn argvs(matches: &[ValidationCommandMatch]) -> Vec<&[String]> {
    matches
        .iter()
        .map(|found| found.normalized_argv.as_slice())
        .collect()
}

#[test]
fn escaped_operators_separate_and_redirect_as_python() -> Result<()> {
    let cases = vectors()?.python_lexing.escaped_operators;
    ensure!(!cases.is_empty(), "no escaped operator vectors");
    let differences = lexing_differences(&cases);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[test]
fn operator_after_redirection_is_its_target_as_python() -> Result<()> {
    let cases = vectors()?.python_lexing.operator_after_redirection;
    ensure!(!cases.is_empty(), "no redirection target vectors");
    let differences = lexing_differences(&cases);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[test]
fn newline_after_redirection_without_a_command_is_its_target_as_python() -> Result<()> {
    let cases = vectors()?.python_lexing.newline_after_redirection;
    ensure!(
        !cases.is_empty(),
        "no vectors with a newline after a redirection"
    );
    let differences = lexing_differences(&cases);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[test]
fn backslash_newline_stays_in_words_as_python() -> Result<()> {
    let cases = vectors()?.python_lexing.backslash_newline;
    ensure!(!cases.is_empty(), "no backslash-newline vectors");
    let differences = lexing_differences(&cases);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[test]
fn newline_runs_are_one_token_as_python() -> Result<()> {
    let cases = vectors()?.python_lexing.newline_runs;
    ensure!(!cases.is_empty(), "no newline run vectors");
    let differences = lexing_differences(&cases);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[test]
fn quoted_operators_separate_and_redirect_as_python() -> Result<()> {
    let cases = vectors()?.python_lexing.quoted_operators;
    ensure!(!cases.is_empty(), "no quoted operator vectors");
    let differences = lexing_differences(&cases);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

/// The evidence flag of the only match of `command` for a `./scripts/ci` matcher with
/// these `evidence_weakening_bare_args_after` entries.
fn requires_confirmation(entries: &[&str], command: &str) -> Result<bool> {
    let config: ValidationDetectionConfig = serde_json::from_value(json!({
        "builtin_matchers_enabled": false,
        "custom_matchers": [{
            "id": "project-ci",
            "label": "Project CI",
            "prefixes": ["./scripts/ci"],
            "evidence_weakening_bare_args_after": entries,
        }],
    }))?;
    let matches = classify_validation_segments(command, Some(&config));
    ensure!(
        matches.len() == 1 && matches[0].matcher_id == "project-ci",
        "{command:?} has one match of the configured matcher"
    );
    ensure!(
        classify_validation_command(command, Some(&config)).as_ref() == matches.first(),
        "{command:?} has the same first match"
    );
    Ok(matches[0].evidence_requires_confirmation)
}

/// Python raises `IndexError` when it reaches an entry without words for a command the
/// matcher matches. The native answer has no error, so it takes the stricter outcome.
#[test]
fn bare_args_entry_without_words_requires_confirmation() -> Result<()> {
    let mut credited = Vec::new();
    for entries in [
        &[""][..],
        &[" \t\r\n"],
        &["./scripts/other", ""],
        &["./scripts/other", " \t\r\n"],
    ] {
        for command in ["./scripts/ci target", "./scripts/ci", "./scripts/ci --fast"] {
            if !requires_confirmation(entries, command)? {
                credited.push(format!("{command:?} with {entries:?}"));
            }
        }
    }
    assert!(
        credited.is_empty(),
        "credited without confirmation:\n{}",
        credited.join("\n")
    );
    Ok(())
}

#[test]
fn bare_args_entry_with_words_weakens_only_its_bare_arguments() -> Result<()> {
    for (entry, command, expected) in [
        ("./scripts/ci", "./scripts/ci target", true),
        ("./scripts/ci", "./scripts/ci", false),
        ("./scripts/ci", "./scripts/ci --fast", false),
        ("./scripts/other", "./scripts/ci target", false),
    ] {
        assert_eq!(
            requires_confirmation(&[entry], command)?,
            expected,
            "{command:?} with {entry:?}"
        );
    }
    Ok(())
}

#[test]
fn config_refuses_what_python_refuses() -> Result<()> {
    let cases = vectors()?.python_config.refused;
    ensure!(!cases.is_empty(), "no refused configuration vectors");
    let differences: Vec<String> = cases
        .into_iter()
        .filter_map(|RefusedConfig { config, reason }| {
            let shown = config.to_string();
            match serde_json::from_value::<ValidationDetectionConfig>(config) {
                Ok(_) => Some(format!("native accepts {shown}, Python: {reason}")),
                Err(error) if error.to_string().contains(&reason) => None,
                Err(error) => Some(format!("native refuses {shown}: {error}, Python: {reason}")),
            }
        })
        .collect();
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[test]
fn config_reads_the_values_python_accepts() -> Result<()> {
    let cases = vectors()?.python_config.accepted;
    ensure!(!cases.is_empty(), "no accepted configuration vectors");
    let mut differences = Vec::new();
    for AcceptedConfig { config, normalized } in cases {
        match serde_json::from_str::<ValidationDetectionConfig>(&config) {
            Ok(read) => {
                let read = serde_json::to_value(&read)?;
                if read != serde_json::from_str::<Value>(&normalized)? {
                    differences.push(format!("{config}: native {read}, Python {normalized}"));
                }
            }
            Err(error) => differences.push(format!("native refuses {config}: {error}")),
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

/// Python reads a lone surrogate escape in a string, and never checks a repeated key's
/// earlier value. Native refuses the JSON text itself: a lone surrogate has no UTF-8 form,
/// and `NaN`, an infinity and an overflowing float are no numbers it reads, wherever they
/// stand. Each refusal gives that reason and stands at that text.
#[test]
fn config_refuses_lone_surrogates_and_non_finite_numbers_python_accepts() -> Result<()> {
    let cases = vectors()?.python_config.accepted_only_by_python;
    // The quote after the escape is where the reader misses the second surrogate.
    let refusals = [
        (r#"\ud800""#, "unexpected end of hex escape"),
        ("NaN", "expected value"),
        ("Infinity", "expected value"),
        ("-Infinity", "invalid number"),
        ("1e999", "number out of range"),
    ];
    ensure!(
        cases.len() == refusals.len(),
        "a lone surrogate, NaN, both infinities and an overflowing float are recorded"
    );
    let mut differences = Vec::new();
    for (AcceptedConfig { config, normalized }, (refused, reason)) in cases.iter().zip(refusals) {
        let start = config
            .find(refused)
            .with_context(|| format!("{config} has no {refused}"))?;
        match serde_json::from_str::<ValidationDetectionConfig>(config) {
            Ok(_) => differences.push(format!("native accepts {config}, as Python: {normalized}")),
            // Columns count from 1.
            Err(error)
                if error.to_string().starts_with(reason)
                    && error.line() == 1
                    && (start + 1..=start + refused.len()).contains(&error.column()) => {}
            Err(error) => differences.push(format!(
                "native refuses {config}: {error}, not {reason} at {refused}"
            )),
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[test]
fn config_refuses_the_types_python_refuses() -> Result<()> {
    let cases = vectors()?.python_config.mistyped;
    ensure!(
        cases.iter().any(|case| case.field.is_empty())
            && cases.iter().any(|case| !case.field.is_empty()),
        "the vectors must mistype the configuration itself and its fields"
    );
    let differences: Vec<String> = cases
        .into_iter()
        .filter_map(|MistypedConfig { config, field }| {
            let error = match serde_json::from_str::<ValidationDetectionConfig>(&config) {
                Ok(_) => return Some(format!("native accepts {config}")),
                Err(error) => error.to_string(),
            };
            if field.is_empty() {
                // A row that is no object is refused with the same words after its field.
                (!error.starts_with("input should be an object"))
                    .then(|| format!("{config}: {error} does not refuse the configuration's type"))
            } else {
                (!error.contains(&field))
                    .then(|| format!("{config}: {error} does not name {field:?}"))
            }
        })
        .collect();
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

fn ids_and_labels(config: &Value) -> Vec<(&Value, &Value)> {
    ["custom_matchers", "wrapper_rules"]
        .iter()
        .filter_map(|key| config[key].as_array())
        .flatten()
        .map(|row| (&row["id"], &row["label"]))
        .collect()
}

fn provenance(matches: &[ValidationCommandMatch]) -> Vec<(&str, &str, &[String])> {
    matches
        .iter()
        .map(|found| {
            (
                found.matcher_id.as_str(),
                found.label.as_str(),
                found.wrapper_chain.as_slice(),
            )
        })
        .collect()
}

#[test]
fn config_trims_ids_and_labels_as_python() -> Result<()> {
    let cases = vectors()?.python_config.trimmed;
    ensure!(!cases.is_empty(), "no trimmed configuration vectors");
    let mut differences = Vec::new();
    for case in cases {
        let config: ValidationDetectionConfig = serde_json::from_value(case.config)
            .with_context(|| format!("Python accepts {}", case.normalized))?;
        let normalized = serde_json::to_value(&config)?;
        if normalized != case.normalized {
            differences.push(format!(
                "config: native {:?}, Python {:?}",
                ids_and_labels(&normalized),
                ids_and_labels(&case.normalized)
            ));
        }
        let matches = classify_validation_segments(&case.input, Some(&config));
        if matches != case.matches {
            differences.push(format!(
                "classify: native {:?}, Python {:?}",
                provenance(&matches),
                provenance(&case.matches)
            ));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}
