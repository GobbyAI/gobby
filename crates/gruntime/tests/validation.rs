//! Per-key config validation: the carrier, its census, `validate_value` over
//! Python's recorded per-key corpus, the validator ports' model-level and
//! per-key cases, `json.rs` and `pystr` casefolding.

use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use gobby_core::config::{Activation, activation_of, is_registered_runtime_key};
use gobby_runtime::json::{self, Json};
use gobby_runtime::pystr;
use gobby_runtime::validation::{self, validate_value};
use serde_json::Value;

const CORPUS: &str = include_str!("fixtures/config_validation_corpus.json");
const CASEFOLD: &str = include_str!("fixtures/casefold_python.json");

fn corpus() -> Result<Value> {
    serde_json::from_str(CORPUS).context("parse config_validation_corpus.json")
}

fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .with_context(|| format!("{field} is not a string in {value}"))
}

fn array<'a>(value: &'a Value, field: &str) -> Result<&'a Vec<Value>> {
    value
        .get(field)
        .and_then(Value::as_array)
        .with_context(|| format!("{field} is not an array"))
}

fn parse(source: &str) -> Result<Json> {
    json::parse(source.as_bytes()).map_err(|error| anyhow::anyhow!("parse {source:?}: {error}"))
}

#[test]
fn carrier_matches_registry() -> Result<()> {
    let carrier = validation::carrier();
    let corpus = corpus()?;
    ensure!(carrier.pydantic_core() == text(&corpus, "pydanticCore")?);
    ensure!(carrier.pydantic() == text(&corpus, "pydantic")?);
    let mut exact = 0usize;
    for spec in carrier.specs() {
        if spec.is_pattern() {
            continue;
        }
        exact += 1;
        let key = spec.key();
        if spec.visibility() == "restricted" {
            ensure!(
                activation_of(key).is_none(),
                "restricted {key} reached the contract"
            );
            continue;
        }
        let expected: Activation = serde_json::from_value(Value::String(spec.activation().into()))
            .with_context(|| format!("activation of {key}"))?;
        ensure!(
            is_registered_runtime_key(key),
            "{key} missing from the contract"
        );
        ensure!(
            activation_of(key) == Some(expected),
            "activation of {key} differs"
        );
    }
    ensure!(exact > 0 && carrier.specs().iter().any(|spec| spec.is_pattern()));
    Ok(())
}

#[test]
fn reachable_census_is_validators_md() -> Result<()> {
    let carrier = validation::carrier();
    let listed: BTreeSet<String> = carrier.functions().iter().cloned().collect();
    let reachable = carrier.reachable_functions();
    assert_eq!(
        reachable, listed,
        "candidate walk differs from the carrier's function list"
    );
    ensure!(
        !listed.iter().any(|name| name.ends_with(".validate_roots")),
        "validate_roots is reachable from DaemonConfig"
    );
    let per_key = carrier.per_key_functions();
    ensure!(!per_key.is_empty() && per_key.is_subset(&listed));
    ensure!(
        per_key.len() < listed.len(),
        "every validator is reachable per key"
    );
    let measured: BTreeSet<String> = array(&corpus()?, "perKeyFunctions")?
        .iter()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        per_key, measured,
        "per-key functions differ from what _validate_value reaches"
    );
    Ok(())
}

/// Every recorded case of one port file: a model-level input validated against
/// the candidate schema's model, or a per-key write through `validate_value`.
fn port_cases_match(port: &str) -> Result<()> {
    let corpus = corpus()?;
    let mut failures = Vec::new();
    let mut seen = 0usize;
    for case in array(&corpus, "ports")? {
        if text(case, "port")? != port {
            continue;
        }
        seen += 1;
        let input = parse(text(case, "input")?)?;
        let answer = match case.get("key").and_then(Value::as_str) {
            Some(key) => validate_value(key, &input).map_err(|error| error.to_string()),
            None => validation::validate_model(text(case, "model")?, &input)
                .map_err(|error| error.to_string()),
        };
        let matched = match (case.get("stored").and_then(Value::as_str), &answer) {
            (Some(stored), Ok(value)) => json::dumps(value) == stored,
            (None, Err(error)) => error == text(case, "error")?,
            _ => false,
        };
        if !matched {
            failures.push(format!("{case} -> {answer:?}"));
        }
    }
    ensure!(seen > 0, "no {port} port cases recorded");
    ensure!(
        failures.is_empty(),
        "{} {port} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    Ok(())
}

#[test]
fn url_ports_match_python() -> Result<()> {
    port_cases_match("urls")
}

#[test]
fn ai_ports_match_python() -> Result<()> {
    port_cases_match("ai")
}

#[test]
fn validation_detection_ports_match_python() -> Result<()> {
    port_cases_match("validation_detection")
}

#[test]
fn per_key_core_cases_match_python() -> Result<()> {
    let corpus = corpus()?;
    let mut failures = Vec::new();
    for case in array(&corpus, "cases")? {
        let key = text(case, "key")?;
        let input = parse(text(case, "input")?)?;
        let answer = validate_value(key, &input);
        let matched = match (case.get("stored").and_then(Value::as_str), &answer) {
            (Some(stored), Ok(value)) => json::dumps(value) == stored,
            (None, Err(error)) => error.to_string() == text(case, "error")?,
            _ => false,
        };
        if !matched {
            failures.push(format!("{case} -> {answer:?}"));
        }
    }
    ensure!(
        failures.is_empty(),
        "{} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    Ok(())
}

#[test]
fn json_py_eq_and_float_repr() -> Result<()> {
    let corpus = corpus()?;
    let vectors = corpus.get("json").context("json vectors")?;
    for vector in array(vectors, "roundTrip")? {
        let source = text(vector, "text")?;
        ensure!(
            json::dumps(&parse(source)?) == text(vector, "dumps")?,
            "dumps of {source}"
        );
    }
    for source in array(vectors, "nativeRejects")? {
        let source = source.as_str().context("nativeRejects entry")?;
        ensure!(
            json::parse(source.as_bytes()).is_err(),
            "{source} was accepted"
        );
    }
    for vector in array(vectors, "floatRepr")? {
        let source = text(vector, "text")?;
        let value: f64 = source.parse().with_context(|| format!("float {source}"))?;
        ensure!(
            json::float_repr(value) == text(vector, "repr")?,
            "repr of {source}"
        );
    }
    for vector in array(vectors, "pyEq")? {
        let (left, right) = (
            parse(text(vector, "left")?)?,
            parse(text(vector, "right")?)?,
        );
        let equal = vector
            .get("equal")
            .and_then(Value::as_bool)
            .context("equal")?;
        ensure!(json::py_eq(&left, &right) == equal, "py_eq {vector}");
        ensure!(
            json::py_eq(&right, &left) == equal,
            "py_eq is not symmetric for {vector}"
        );
    }
    Ok(())
}

#[test]
fn pystr_casefold_matches_python_on_every_code_point() -> Result<()> {
    let fixture: Value = serde_json::from_str(CASEFOLD).context("parse casefold_python.json")?;
    let folds = fixture
        .get("folds")
        .and_then(Value::as_object)
        .context("folds")?;
    let recorded: BTreeSet<String> = array(&fixture, "d18")?
        .iter()
        .filter_map(|row| row.as_str().map(str::to_owned))
        .collect();
    let mut mismatches = BTreeSet::new();
    for code in (0..=0x10FFFFu32).filter(|code| !(0xD800..=0xDFFF).contains(code)) {
        let character = char::from_u32(code).context("scalar value")?.to_string();
        let expected = folds
            .get(&format!("{code:04X}"))
            .and_then(Value::as_str)
            .unwrap_or(&character);
        if pystr::casefold(&character) != expected {
            mismatches.insert(format!("{code:04X}"));
        }
    }
    ensure!(
        mismatches == recorded,
        "casefold mismatches not recorded as D18 rows: {mismatches:?}"
    );
    Ok(())
}
