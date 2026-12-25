//! Complete-candidate config validation over Python's recorded answers
//! (`tests/config/test_candidate_validation_corpus.py`).

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use gobby_runtime::json::{self, Json};
use gobby_runtime::validation::candidate::{
    Accepted, Binding, CandidateError, ConfigPatch, LocatedTreeError, SecretUpdate, StoredConfig,
    TreeError, desired_config, document_candidate, document_candidate_located, secret_name,
    validate_candidate,
};
use serde::Deserialize;

const CORPUS: &str = include_str!("fixtures/candidate_validation_corpus.json");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Corpus {
    candidates: Vec<CandidateCase>,
    floor_rows: Vec<CandidateCase>,
    lax_only: Vec<LaxOnlyCase>,
    mutations: Vec<MutationCase>,
    #[cfg(unix)]
    build_roots: Vec<MutationCase>,
    secret_names: Vec<(String, String)>,
}

type Bindings = BTreeMap<String, (String, Option<String>)>;

#[derive(Deserialize)]
struct CandidateCase {
    name: String,
    values: String,
    bindings: Bindings,
    #[serde(default)]
    scope: Vec<String>,
    stored: Option<String>,
    invalid: Option<String>,
    integrity: Option<String>,
}

#[derive(Deserialize)]
struct LaxOnlyCase {
    name: String,
    values: String,
    strict: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MutationCase {
    name: String,
    overrides: String,
    bindings: Bindings,
    stored_secrets: BTreeMap<String, String>,
    values: String,
    unset: Vec<String>,
    secrets: Vec<SecretCase>,
    allow_internal: bool,
    accepted: Option<String>,
    #[serde(default)]
    references: BTreeMap<String, String>,
    invalid: Option<String>,
    key: Option<String>,
    integrity: Option<String>,
}

#[derive(Deserialize)]
struct SecretCase {
    key: String,
    plaintext: String,
    name: Option<String>,
}

fn corpus() -> Result<Corpus> {
    serde_json::from_str(CORPUS).context("parse candidate_validation_corpus.json")
}

fn pairs(text: &str) -> Result<Vec<(String, Json)>> {
    match json::parse(text.as_bytes()) {
        Ok(Json::Object(entries)) => Ok(entries),
        other => bail!("not a JSON object: {other:?}"),
    }
}

fn bindings(recorded: &Bindings) -> BTreeMap<String, Binding> {
    recorded
        .iter()
        .map(|(key, (reference, plaintext))| {
            (
                key.clone(),
                Binding {
                    reference: reference.clone(),
                    plaintext: plaintext.clone(),
                },
            )
        })
        .collect()
}

fn project(config: &Json, scope: &[String]) -> Result<String> {
    let Json::Object(fields) = config else {
        bail!("the config is not an object");
    };
    let projected = scope
        .iter()
        .map(|name| {
            fields
                .iter()
                .find(|(field, _)| field == name)
                .cloned()
                .with_context(|| format!("{name} is missing"))
        })
        .collect::<Result<_>>()?;
    Ok(json::dumps(&Json::Object(projected)))
}

/// Why `answer` differs from the recorded case, if it does.
fn tree_difference(
    case: &CandidateCase,
    answer: Result<Json, TreeError>,
) -> Result<Option<String>> {
    let (actual, expected) = match answer {
        Ok(config) => (project(&config, &case.scope)?, &case.stored),
        Err(TreeError::Invalid(detail)) => (detail, &case.invalid),
        Err(TreeError::Integrity(message)) => (message, &case.integrity),
        Err(error) => bail!("{}: {error}", case.name),
    };
    Ok((expected.as_ref() != Some(&actual)).then(|| format!("{}: {actual}", case.name)))
}

fn check_candidates(cases: Vec<CandidateCase>) -> Result<()> {
    ensure!(!cases.is_empty(), "no candidates recorded");
    let mut differences = Vec::new();
    for case in cases {
        let stored = StoredConfig {
            overrides: pairs(&case.values)?,
            bindings: bindings(&case.bindings),
        };
        differences.extend(tree_difference(&case, desired_config(&stored))?);
    }
    ensure!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[test]
fn candidates_match_python() -> Result<()> {
    check_candidates(corpus()?.candidates)
}

#[test]
fn floor_rows_match_python() -> Result<()> {
    check_candidates(corpus()?.floor_rows)
}

#[test]
fn document_candidates_have_no_bindings() -> Result<()> {
    let mut differences = Vec::new();
    let mut unbound = 0usize;
    for case in corpus()?.candidates {
        let answer = document_candidate(&pairs(&case.values)?);
        if case.bindings.is_empty() {
            unbound += 1;
            differences.extend(tree_difference(&case, answer)?);
        } else {
            ensure!(
                matches!(&answer, Err(TreeError::Integrity(message))
                    if message.starts_with("Missing resolved secret binding")),
                "{}: {answer:?}",
                case.name
            );
        }
    }
    ensure!(
        unbound > 0 && differences.is_empty(),
        "{}",
        differences.join("\n")
    );
    Ok(())
}

/// The located errors are the joined detail taken apart: joined back, they equal it byte
/// for byte, and every other answer is the same.
#[test]
fn located_errors_join_to_the_detail() -> Result<()> {
    let mut invalid = 0usize;
    let mut nested = 0usize;
    for case in corpus()?.candidates {
        let values = pairs(&case.values)?;
        let joined = document_candidate(&values);
        let located = document_candidate_located(&values);
        match (&joined, &located) {
            (Ok(tree), Ok(located_tree)) => ensure!(tree == located_tree, "{}", case.name),
            (Err(TreeError::Invalid(detail)), Err(LocatedTreeError::Invalid(errors))) => {
                invalid += 1;
                nested += errors.iter().filter(|error| !error.loc.is_empty()).count();
                let rejoined: Vec<String> = errors
                    .iter()
                    .map(|error| {
                        if error.loc.is_empty() {
                            error.message.clone()
                        } else {
                            format!("{}: {}", error.loc, error.message)
                        }
                    })
                    .collect();
                ensure!(rejoined.join("; ") == *detail, "{}: {errors:?}", case.name);
            }
            (Err(TreeError::Integrity(left)), Err(LocatedTreeError::Integrity(right)))
            | (Err(TreeError::Unported(left)), Err(LocatedTreeError::Unported(right))) => {
                ensure!(left == right, "{}", case.name);
            }
            _ => bail!("{}: {joined:?} against {located:?}", case.name),
        }
    }
    ensure!(
        invalid > 0 && nested > 0,
        "the corpus reaches no located refusal"
    );
    Ok(())
}

/// The D18 rows: Python converts these values when it checks a whole config.
#[test]
fn values_only_python_converts_are_refused() -> Result<()> {
    let cases = corpus()?.lax_only;
    ensure!(!cases.is_empty(), "no case recorded");
    for case in cases {
        let overrides = pairs(&case.values)?;
        let document = document_candidate(&overrides);
        let desired = desired_config(&StoredConfig {
            overrides,
            bindings: BTreeMap::new(),
        });
        for answer in [document, desired] {
            ensure!(
                matches!(&answer, Err(TreeError::Invalid(detail)) if *detail == case.strict),
                "{}: {answer:?}",
                case.name
            );
        }
    }
    Ok(())
}

fn mutate(case: &MutationCase) -> Result<Result<Accepted, CandidateError>> {
    let stored = StoredConfig {
        overrides: pairs(&case.overrides)?,
        bindings: bindings(&case.bindings),
    };
    let patch = ConfigPatch {
        values: pairs(&case.values)?,
        unset: case.unset.iter().cloned().collect(),
        secrets: case
            .secrets
            .iter()
            .map(|secret| {
                (
                    secret.key.clone(),
                    SecretUpdate {
                        plaintext: secret.plaintext.clone(),
                        name: secret.name.clone(),
                        category: "general".to_string(),
                        description: None,
                    },
                )
            })
            .collect(),
    };
    let secrets = case
        .stored_secrets
        .iter()
        .map(|(name, plaintext)| (name.clone(), Ok(plaintext.clone())))
        .collect();
    Ok(validate_candidate(
        &patch,
        &stored,
        secrets,
        case.allow_internal,
    ))
}

#[test]
fn mutations_match_python() -> Result<()> {
    check_mutations(corpus()?.mutations)
}

fn validate_hook_timing_save(values: &str) -> Result<Result<Accepted, CandidateError>> {
    Ok(validate_candidate(
        &ConfigPatch {
            values: pairs(values)?,
            unset: Default::default(),
            secrets: Vec::new(),
        },
        &StoredConfig {
            overrides: Vec::new(),
            bindings: BTreeMap::new(),
        },
        BTreeMap::new(),
        false,
    ))
}

#[test]
fn save_rejects_a_negative_audit_drain_margin() -> Result<()> {
    let answer = validate_hook_timing_save(r#"{"logging.allow_audit_drain_margin_seconds":-1}"#)?;
    assert!(
        matches!(&answer, Err(CandidateError::Invalid { key: Some(key), message })
            if key == "logging.allow_audit_drain_margin_seconds"
                && message.contains("greater than or equal to 0")),
        "unexpected validation: {answer:?}"
    );
    Ok(())
}

#[test]
fn save_accepts_ordered_hook_inbox_durations_and_zero_audit_margin() -> Result<()> {
    let values = r#"{
        "hooks.hook_inbox_barrier_poll_ms":80,
        "hooks.hook_inbox_barrier_budget_seconds":0.08,
        "hooks.hook_inbox_barrier_hard_limit_seconds":0.08,
        "logging.allow_audit_shutdown_timeout_seconds":8.0,
        "logging.allow_audit_drain_margin_seconds":0
    }"#;
    assert!(validate_hook_timing_save(values)?.is_ok());
    Ok(())
}

#[test]
fn save_rejects_a_hook_inbox_poll_longer_than_the_progress_budget() -> Result<()> {
    let values = r#"{"hooks.hook_inbox_barrier_poll_ms":6000}"#;
    let answer = validate_hook_timing_save(values)?;
    assert!(
        matches!(&answer, Err(CandidateError::Invalid { message, .. })
            if message.contains("hook_inbox_barrier_poll_ms")
                && message.contains("hook_inbox_barrier_budget_seconds")),
        "unexpected validation: {answer:?}"
    );
    Ok(())
}

#[test]
fn save_rejects_a_hook_inbox_progress_budget_longer_than_the_hard_limit() -> Result<()> {
    let values = r#"{"hooks.hook_inbox_barrier_hard_limit_seconds":4.0}"#;
    let answer = validate_hook_timing_save(values)?;
    assert!(
        matches!(&answer, Err(CandidateError::Invalid { message, .. })
            if message.contains("hook_inbox_barrier_budget_seconds")
                && message.contains("hook_inbox_barrier_hard_limit_seconds")),
        "unexpected validation: {answer:?}"
    );
    Ok(())
}

/// The corpus names the folder and the home by placeholder; its docstring gives the layout.
#[cfg(unix)]
#[test]
fn build_root_refusals_match_python() -> Result<()> {
    let folder = tempfile::tempdir()?;
    // JSON escapes every special character in this name, so a swap in JSON text breaks on it.
    let root = folder.path().canonicalize()?.join("a\"\\é");
    std::fs::create_dir_all(root.join("dir"))?;
    std::fs::write(root.join("file"), "")?;
    std::os::unix::fs::symlink(root.join("dir"), root.join("link"))?;
    let root = root.to_str().context("a UTF-8 folder")?;
    let home = std::env::home_dir().context("the account has a home")?;
    let home = home.to_str().context("a UTF-8 home")?;
    let placed = |text: &str| text.replace("@root@", root).replace("@home@", home);
    let placed_values = |text: &str| -> Result<String> {
        let values = pairs(text)?.into_iter().map(|(key, value)| match value {
            Json::Str(text) => (key, Json::Str(placed(&text))),
            other => (key, other),
        });
        Ok(json::dumps(&Json::Object(values.collect())))
    };
    let mut cases = corpus()?.build_roots;
    for case in &mut cases {
        case.values = placed_values(&case.values)?;
        case.accepted = case.accepted.as_deref().map(placed_values).transpose()?;
        case.invalid = case.invalid.as_deref().map(placed);
    }
    check_mutations(cases)
}

fn check_mutations(cases: Vec<MutationCase>) -> Result<()> {
    let mut differences = Vec::new();
    for case in cases {
        let matches = match mutate(&case)? {
            Ok(Accepted { values, references }) => {
                case.accepted == Some(json::dumps(&Json::Object(values)))
                    && case.references == references
            }
            Err(CandidateError::Invalid { message, key }) => {
                case.invalid == Some(message) && case.key == key
            }
            Err(CandidateError::Internal(message)) => case.integrity == Some(message),
            Err(CandidateError::Secret(_)) => false,
        };
        if !matches {
            differences.push(format!("{}: {:?}", case.name, mutate(&case)?));
        }
    }
    ensure!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

#[test]
fn secret_names_match_python() -> Result<()> {
    for (key, name) in corpus()?.secret_names {
        assert_eq!(secret_name(&key), name, "{key}");
    }
    Ok(())
}
