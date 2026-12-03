//! The YAML 1.2 reading of imported config documents: hand-written vectors, the rows
//! where Python's YAML 1.1 reading is wrong, the library's two limits, and errors that
//! never quote the document.

use anyhow::{Context, Result, ensure};
use gobby_runtime::json::{self, Json};
use gobby_runtime::validation::candidate::{TreeError, document_candidate};
use gobby_runtime::yaml::{self, YamlError};

const VECTORS: &str = include_str!("fixtures/yaml12_vectors.json");
const KNOWN_BAD: &str = include_str!("../../../tests/contracts/config_known_bad.json");

fn field<'a>(value: &'a Json, name: &str) -> Result<&'a Json> {
    let Json::Object(entries) = value else {
        anyhow::bail!("{} is not an object", json::dumps(value));
    };
    entries
        .iter()
        .find_map(|(key, value)| (key == name).then_some(value))
        .with_context(|| format!("{} has no {name}", json::dumps(value)))
}

fn text<'a>(value: &'a Json, name: &str) -> Result<&'a str> {
    match field(value, name)? {
        Json::Str(text) => Ok(text),
        other => anyhow::bail!("{name} is {}", json::dumps(other)),
    }
}

fn items(value: &Json) -> Result<&[Json]> {
    match value {
        Json::Array(items) if !items.is_empty() => Ok(items),
        _ => anyhow::bail!("expected a list with items"),
    }
}

/// The JSON text of an expected value, whose `{"$float": ...}` is a non-finite float.
fn value_text(expected: &Json) -> Result<String> {
    fn decode(value: &Json) -> Result<Json> {
        Ok(match value {
            Json::Array(items) => Json::Array(items.iter().map(decode).collect::<Result<_>>()?),
            Json::Object(entries) => match entries.as_slice() {
                [(key, Json::Str(name))] if key == "$float" => Json::Float(name.parse()?),
                _ => Json::Object(
                    entries
                        .iter()
                        .map(|(key, value)| Ok((key.clone(), decode(value)?)))
                        .collect::<Result<_>>()?,
                ),
            },
            other => other.clone(),
        })
    }
    Ok(json::dumps(&decode(expected)?))
}

/// What `expected` asks for, in the form [`outcome`] gives.
fn wanted(expected: &Json) -> Result<String> {
    if let Json::Object(entries) = expected
        && let [(key, Json::Str(value))] = entries.as_slice()
    {
        match key.as_str() {
            "error" => return Ok(format!("error: {value}")),
            "nonStringKey" => return Ok(format!("non-string key: {value}")),
            _ => {}
        }
    }
    value_text(expected)
}

/// `json.dumps` text keeps integers, floats, key order and NaN apart.
fn outcome(document: &str) -> String {
    match yaml::load(document) {
        Ok(value) => json::dumps(&value),
        Err(YamlError::NonStringKey(key)) => format!("non-string key: {key}"),
        Err(error) => format!("error: {error}"),
    }
}

#[test]
fn vectors_match_expected() -> Result<()> {
    let vectors = json::parse(VECTORS.as_bytes())?;
    let mut failures = Vec::new();
    for vector in items(&vectors)? {
        let document = text(vector, "yaml")?;
        let wanted = wanted(field(vector, "expected")?)?;
        let outcome = outcome(document);
        if outcome != wanted {
            failures.push(format!("{document:?}: wanted {wanted}, got {outcome}"));
        }
    }
    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

#[test]
fn known_bad_rows_read_correct() -> Result<()> {
    let registry = json::parse(KNOWN_BAD.as_bytes())?;
    let mut failures = Vec::new();
    for row in items(field(&registry, "rows")?)? {
        let control = field(row, "control")?;
        for (document, expected) in [
            (text(row, "input")?, field(row, "correct")?),
            (text(control, "input")?, field(control, "python_observed")?),
        ] {
            let wanted = wanted(expected)?;
            let outcome = outcome(document);
            if outcome != wanted {
                failures.push(format!(
                    "{} {document:?}: wanted {wanted}, got {outcome}",
                    text(row, "id")?
                ));
            }
        }
    }
    ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

/// Python's parse error quotes the line it fails on, which can hold a plaintext secret.
#[test]
fn error_text_has_no_source_snippet() -> Result<()> {
    const SECRET: &str = "hunter2";
    for document in [
        "a: hunter2: b\n",
        "hunter2: [1, 2",
        "a: \"hunter2\\q\"\n",
        "a: hunter2\n  b: 1\n",
        "a: !!int hunter2\n",
        "a: !!bool hunter2\n",
        "a: !!float hunter2\n",
        "a: !!null hunter2\n",
        "a: !hunter2 1\n",
        "hunter2: !foo 1\n",
        "a: *hunter2\n",
        "? [hunter2]\n: 1\n",
        "hunter2: {1: hunter2}\n",
        "a: hunter2\n---\nb: hunter2\n",
        "a: hunter2\u{1}\n",
        "hunter2: &x [*x]\n",
    ] {
        let Err(error) = yaml::load(document) else {
            anyhow::bail!("{document:?} was read");
        };
        ensure!(
            !error.to_string().contains(SECRET) && !format!("{error:?}").contains(SECRET),
            "{document:?} gives {error:?}: {error}"
        );
    }
    Ok(())
}

/// A `yaml_serde` 0.10.4 defect, which serde gives no way to see: an anchor that follows
/// a redefined one takes its number, so `d` is 3 where YAML 1.2 says 2. PyYAML refuses
/// every redefined anchor. A library version that fixes this fails here.
#[test]
fn an_anchor_after_a_redefined_one_takes_its_aliases() {
    assert_eq!(
        outcome("a: &x 1\nb: &x 2\nc: &y 3\nd: *x\n"),
        r#"{"a": 1, "b": 2, "c": 3, "d": 3}"#
    );
}

/// The library reads a whole number too large for a float as text, so no digit is lost and
/// a number field refuses it.
#[test]
fn a_whole_number_past_every_float_stays_text() -> Result<()> {
    const KEY: &str = "daemon_health_check_interval";
    let digits = "9".repeat(400);
    for number in [digits.clone(), format!("-{digits}")] {
        let Json::Object(values) = yaml::load(&format!("{KEY}: {number}\n"))? else {
            anyhow::bail!("the document is not an object");
        };
        assert_eq!(values, [(KEY.to_string(), Json::Str(number))]);
        let answer = document_candidate(&values);
        ensure!(
            matches!(&answer, Err(TreeError::Invalid(detail))
                if *detail == format!("{KEY}: Input should be a valid number")),
            "{answer:?}"
        );
    }
    Ok(())
}

/// The coordinator approved the library's two limits as recorded differences: each
/// refusal has its own variant, which the document routes answer with a 400.
#[test]
fn library_limits_per_batch_item_2() -> Result<()> {
    // One list of `repeats` aliases, itself repeated `repeats` times, makes
    // `repeats * (repeats + 2)` alias reads out of `2 * repeats + padding + 5` events.
    let repetition = |padding: usize| {
        let repeats = 250;
        format!(
            "[&x 1, &y [{}], {}, {}]",
            vec!["*x"; repeats].join(", "),
            vec!["*y"; repeats].join(", "),
            vec!["0"; padding].join(", "),
        )
    };
    ensure!(yaml::load(&repetition(125)).is_ok(), "100 reads an event");
    let error = yaml::load(&repetition(124)).unwrap_err();
    ensure!(error == YamlError::RepetitionLimit, "{error:?}");
    ensure!(error.to_string() == "Invalid YAML: repetition limit exceeded");

    let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    ensure!(yaml::load(&nested(128)).is_ok(), "128 open collections");
    let error = yaml::load(&nested(129)).unwrap_err();
    ensure!(
        error
            == YamlError::NestingLimit {
                line: 1,
                column: 129
            },
        "{error:?}"
    );
    ensure!(error.to_string() == "Invalid YAML at line 1, column 129");

    // A list that holds itself nests without end. Here it starts the document, where
    // the library writes the error with no position.
    let error = yaml::load("&x [*x]").unwrap_err();
    ensure!(
        error == YamlError::NestingLimit { line: 1, column: 1 },
        "{error:?}"
    );

    // A key with the limit's own words is no limit.
    let error = yaml::load("recursion limit exceeded: !foo 1\n").unwrap_err();
    ensure!(
        error
            == YamlError::Syntax {
                line: 1,
                column: 27
            },
        "{error:?}"
    );
    Ok(())
}
