//! Per-key config validation: the carrier, its census, `validate_value` over
//! the frozen Python per-key corpus, the validator ports' model-level and
//! per-key cases, `json.rs` and `pystr` case mappings.

use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use gobby_core::config::{Activation, activation_of, exact_key_default, is_registered_runtime_key};
use gobby_runtime::json::{self, Json};
use gobby_runtime::pystr;
use gobby_runtime::validation::{self, validate_value};
use serde_json::Value;

const CORPUS: &str = include_str!("fixtures/config_validation_corpus.json");
const CASEFOLD: &str = include_str!("fixtures/casefold_python.json");
const CARRIER: &str = include_str!("../assets/runtime_config_validation.json");
const FROZEN_POLICY: &str =
    include_str!("../../gcore/src/config/tests/fixtures/contract_policy_vectors.json");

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
fn rust_only_defaults_pass_write_validation() -> Result<()> {
    let registry: Value = serde_json::from_str(include_str!(
        "../../gcore/assets/config/runtime_config_registry.json"
    ))?;
    let rows: Vec<_> = array(&registry, "entries")?
        .iter()
        .filter(|row| row["rustOnly"].as_bool() == Some(true))
        .collect();
    ensure!(!rows.is_empty(), "registry has no Rust-only keys");
    for row in rows {
        let key = text(row, "key")?;
        let default = row
            .get("default")
            .with_context(|| format!("missing default for {key}"))?;
        validate_value(key, &parse(&default.to_string())?)
            .with_context(|| format!("write validation rejected the default for {key}"))?;
    }
    Ok(())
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

// Follow the same JSON-strict branches as the Python recorder's function census.
fn calls_function(schema: &Value) -> bool {
    match schema {
        Value::Object(fields) => match fields.get("type").and_then(Value::as_str) {
            Some("json-or-python") => calls_function(&schema["json_schema"]),
            Some("lax-or-strict") => calls_function(&schema["strict_schema"]),
            Some(kind) if kind.starts_with("function-") => true,
            _ => fields.iter().any(|(name, value)| {
                !matches!(
                    name.as_str(),
                    "metadata" | "serialization" | "config" | "function"
                ) && calls_function(value)
            }),
        },
        Value::Array(elements) => elements.iter().any(calls_function),
        _ => false,
    }
}

fn probe_key(pattern: &str, field: &str) -> String {
    pattern
        .split('.')
        .map(|part| match part {
            "{field}" => field,
            placeholder if placeholder.starts_with('{') => "probe",
            literal => literal,
        })
        .collect::<Vec<_>>()
        .join(".")
}

#[test]
fn corpus_covers_every_function_free_key() -> Result<()> {
    let fixture = corpus()?;
    let cases = array(&fixture, "cases")?;
    let covered = cases
        .iter()
        .map(|case| text(case, "key"))
        .collect::<Result<BTreeSet<_>>>()?;
    let frozen_policy =
        serde_json::from_str(FROZEN_POLICY).context("parse frozen policy vectors")?;
    let mut frozen = array(&frozen_policy, "vectors")?
        .iter()
        .map(|row| text(row, "key"))
        .collect::<Result<BTreeSet<_>>>()?;
    // These expansion limits have frozen validation rows even though the policy vectors predate them.
    frozen.extend([
        "gobby-tasks.expansion.repository_context_file_max_bytes",
        "gobby-tasks.expansion.repository_context_total_max_bytes",
    ]);

    let carrier = serde_json::from_str(CARRIER).context("parse runtime validation carrier")?;
    let mut expected = BTreeSet::new();
    for spec in array(&carrier, "specs")? {
        let pattern = text(spec, "key")?;
        let fields = array(spec, "fields")?;
        let is_pattern = spec["pattern"].as_bool().context("carrier pattern flag")?;
        let probes = if is_pattern && !fields.is_empty() {
            fields.as_slice()
        } else {
            std::slice::from_ref(spec)
        };
        for probe in probes {
            let key = if is_pattern {
                probe_key(
                    pattern,
                    probe.get("name").and_then(Value::as_str).unwrap_or("probe"),
                )
            } else {
                pattern.to_owned()
            };
            if frozen.contains(key.as_str()) && !calls_function(&probe["schema"]) {
                expected.insert(key);
            }
        }
    }
    ensure!(
        !expected.is_empty(),
        "empty frozen function-free key census"
    );
    let missing: Vec<_> = expected
        .iter()
        .filter(|key| !covered.contains(key.as_str()))
        .collect();
    ensure!(
        missing.is_empty(),
        "missing frozen validation rows: {missing:?}"
    );
    ensure!(cases.iter().any(|case| case.get("stored").is_some()));
    ensure!(
        cases
            .iter()
            .any(|case| case["waiver"] == "a1-config.patch.validation-detail")
    );
    ensure!(cases.iter().any(|case| {
        case["error"]
            .as_str()
            .is_some_and(|error| error.contains("non-finite"))
    }));

    let mut witnessed = array(&fixture, "ports")?
        .iter()
        .map(|case| text(case, "function").map(str::to_owned))
        .collect::<Result<BTreeSet<_>>>()?;
    port_cases_match("frozen validator", |_| true)?;
    // The frozen rows name neither of these IDs. Exercise their dispatch through the model.
    for (model, validator, input, detail) in [
        (
            "gobby.config.ai.DecisionsConfig",
            "validate_api_base",
            r#"{"api_base":"ws://h","model":"m"}"#,
            "api_base must use http/https",
        ),
        (
            "gobby.config.sessions.WakeReplayDelayConfig",
            "validate_delay_order",
            r#"{"min_seconds":2,"max_seconds":1}"#,
            "min_seconds must be less than or equal to max_seconds",
        ),
    ] {
        let answer = validation::validate_model(model, &parse(input)?);
        ensure!(
            matches!(&answer, Err(validation::ModelError::Invalid(message)) if message.contains(detail)),
            "unexpected validation result for {model}.{validator}: {answer:?}"
        );
        witnessed.insert(format!("{model}.{validator}"));
    }
    let reachable = validation::carrier().reachable_functions();
    let missing: Vec<_> = reachable.difference(&witnessed).collect();
    ensure!(
        missing.is_empty(),
        "reachable validators without a port case: {missing:?}"
    );
    Ok(())
}

#[test]
fn retired_python_contract_cases_hold() -> Result<()> {
    let defaults = validation::validate_model("gobby.config.app.DaemonConfig", &parse("{}")?)?;
    let defaults: Value = serde_json::from_str(&json::dumps(&defaults))?;
    let skill_key = "workflow.tdd_skill";
    let skill_default = defaults["workflow"]["tdd_skill"]
        .as_str()
        .filter(|value| !value.is_empty())
        .context("workflow.tdd_skill has no nonempty model default")?;
    assert_eq!(
        exact_key_default(skill_key).and_then(Value::as_str),
        Some(skill_default)
    );
    for source in [r#""fixture-check""#, "null"] {
        assert_eq!(
            json::dumps(&validate_value(skill_key, &parse(source)?)?),
            source,
            "{skill_key}: {source}"
        );
    }

    for (key, pointer, default, accepted, rejected) in [
        (
            "max_active_agents",
            "/max_active_agents",
            20,
            &["1", "1000"][..],
            &["0", "1001"][..],
        ),
        (
            "workflow.ownership_release_lock_timeout_ms",
            "/workflow/ownership_release_lock_timeout_ms",
            1000,
            &["250"][..],
            &["0", "-1", "2.5", r#""250""#, "null", "true"][..],
        ),
        (
            "workflow.ownership_release_statement_timeout_ms",
            "/workflow/ownership_release_statement_timeout_ms",
            5000,
            &["250"][..],
            &["0", "-1", "2.5", r#""250""#, "null", "true"][..],
        ),
        (
            "workflow.checkout_root_cache_max_entries",
            "/workflow/checkout_root_cache_max_entries",
            1024,
            &["3"][..],
            &["0", "-1", "2.5", r#""3""#, "null", "true"][..],
        ),
    ] {
        assert_eq!(
            defaults.pointer(pointer).and_then(Value::as_i64),
            Some(default),
            "{key} model default"
        );
        assert_eq!(
            exact_key_default(key).and_then(Value::as_i64),
            Some(default),
            "{key} contract default"
        );
        for source in accepted {
            assert_eq!(
                json::dumps(&validate_value(key, &parse(source)?)?),
                *source,
                "{key}: {source}"
            );
        }
        for source in rejected {
            let answer = validate_value(key, &parse(source)?);
            ensure!(
                matches!(&answer, Err(validation::ValueError::Invalid { key: actual, .. }) if actual == key),
                "expected {key} to reject {source}, got {answer:?}"
            );
        }
    }

    for key in [
        "mcp_client_proxy.description_prompt_bytes",
        "mcp_client_proxy.description_output_bytes",
    ] {
        assert_eq!(json::dumps(&validate_value(key, &parse("1")?)?), "1");
        for source in ["0", "-1"] {
            let answer = validate_value(key, &parse(source)?);
            ensure!(
                matches!(&answer, Err(validation::ValueError::Invalid { key: actual, .. }) if actual == key),
                "expected {key} to reject {source}, got {answer:?}"
            );
        }
    }
    for (field, default) in [
        ("pending_message_context_budget", 6500),
        ("pending_message_inline_limit", 2000),
        ("grok_pending_message_selection", 16),
    ] {
        let key = format!("hooks.{field}");
        assert_eq!(
            defaults["hooks"][field].as_i64(),
            Some(default),
            "{key} model default"
        );
        assert_eq!(
            exact_key_default(&key).and_then(Value::as_i64),
            Some(default),
            "{key} contract default"
        );
    }
    Ok(())
}

/// The top-level fields a case records (`scope`), in the recorded order; the
/// whole dump when the case names none.
fn project(case: &Value, value: Json) -> Json {
    let Some(scope) = case.get("scope").and_then(Value::as_array) else {
        return value;
    };
    let Json::Object(fields) = value else {
        return value;
    };
    Json::Object(
        scope
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|name| fields.iter().find(|(field, _)| field == name).cloned())
            .collect(),
    )
}

/// Every recorded case the filter selects: a model-level input validated
/// against the candidate schema's model, or a per-key write through
/// `validate_value`.
fn port_cases_match(label: &str, selects: impl Fn(&Value) -> bool) -> Result<()> {
    let corpus = corpus()?;
    let mut failures = Vec::new();
    let mut seen = 0usize;
    for case in array(&corpus, "ports")? {
        if !selects(case) {
            continue;
        }
        seen += 1;
        let input = parse(text(case, "input")?)?;
        let answer = match case.get("key").and_then(Value::as_str) {
            Some(key) => validate_value(key, &input).map_err(|error| error.to_string()),
            None => validation::validate_model(text(case, "model")?, &input)
                .map(|value| project(case, value))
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
    ensure!(seen > 0, "no {label} cases recorded");
    ensure!(
        failures.is_empty(),
        "{} {label} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    Ok(())
}

fn port_is(port: &'static str) -> impl Fn(&Value) -> bool {
    move |case| case.get("port").and_then(Value::as_str) == Some(port)
}

#[test]
fn misc_ports_match_python() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- port_cases_match asserts a selected case exists and each matches Python with ensure!
    port_cases_match("misc", port_is("misc"))
}

/// V44 key rules: strip, casefold, empty, then duplicate, in Python's order.
/// No case reaches the context-limit floor (pair 43-44).
#[test]
fn provider_key_rules_in_python_order() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- port_cases_match asserts a selected case exists and each matches Python with ensure!
    port_cases_match("hooks", port_is("hooks"))
}

#[test]
fn context_limit_floor_uses_ingress_minimum() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- port_cases_match asserts a selected case exists and each matches Python with ensure!
    port_cases_match("hooks_floor", port_is("hooks_floor"))
}

/// hooks.blocking_call_reserve is `ge=0` (hooks.py:83). The per-key stage reads a bare float,
/// so the whole-candidate model is where a negative or NaN reserve is refused.
#[test]
fn blocking_call_reserve_refuses_negative_and_nan() -> Result<()> {
    const MODEL: &str = "gobby.config.hooks.HookTimeoutConfig";
    let reserve = |value: Json| Json::Object(vec![("blocking_call_reserve".to_string(), value)]);
    for accepted in ["0", "0.0", "2.5"] {
        let value = reserve(parse(accepted)?);
        ensure!(
            validation::validate_model(MODEL, &value).is_ok(),
            "{accepted} refused"
        );
    }
    let refusal = validation::validate_model(MODEL, &reserve(parse("-1")?))
        .err()
        .context("-1 accepted")?
        .to_string();
    ensure!(
        refusal.contains("blocking_call_reserve")
            && refusal.contains("Input should be greater than or equal to 0"),
        "{refusal}"
    );
    // JSON text carries no NaN; a value built in memory still meets the bound.
    ensure!(
        validation::validate_model(MODEL, &reserve(Json::Float(f64::NAN))).is_err(),
        "NaN accepted"
    );
    Ok(())
}

/// V74 never runs its own message: the Literal check refuses first.
#[test]
fn injection_format_answers_the_literal_message() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- port_cases_match asserts a selected case exists and each matches Python with ensure!
    port_cases_match("injection_format", |case| {
        case.get("function").and_then(Value::as_str)
            == Some("gobby.config.skills.SkillsConfig.validate_injection_format")
    })
}

/// Validators that never raise (clamps, defaults, normalisation) show their effect.
#[test]
fn never_raising_validators_apply_their_effect() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- port_cases_match asserts a selected case exists and each matches Python with ensure!
    port_cases_match("effect", |case| {
        case.get("expect").and_then(Value::as_str) == Some("effect")
    })
}

#[test]
fn url_ports_match_python() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- port_cases_match asserts a selected case exists and each matches Python with ensure!
    port_cases_match("urls", port_is("urls"))
}

#[test]
fn ai_ports_match_python() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- port_cases_match asserts a selected case exists and each matches Python with ensure!
    port_cases_match("ai", port_is("ai"))
}

#[test]
fn validation_detection_ports_match_python() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- port_cases_match asserts a selected case exists and each matches Python with ensure!
    port_cases_match("validation_detection", port_is("validation_detection"))
}

#[test]
fn code_index_ports_match_python() -> Result<()> {
    // test-quality: allow NO_ASSERTION -- port_cases_match asserts a selected case exists and each matches Python with ensure!
    port_cases_match("code_index", port_is("code_index"))
}

/// Python reads the host's zone files; native reads tzdata 2026.1's own name list, in
/// its exact spelling. The refused names are the recorded D84 difference: a Mac accepts
/// `utc` and `us/pacific` (case-insensitive files) and `posixrules`.
#[test]
fn timezone_accepts_exactly_tzdata_zones() -> Result<()> {
    let answer = |name: &str| {
        validation::validate_model(
            "gobby.config.code_index.CodeIndexConfig",
            &Json::Object(vec![(
                "nightly_repair_timezone".into(),
                Json::Str(name.into()),
            )]),
        )
        .map_err(|error| error.to_string())
    };
    let zones: Vec<&str> = include_str!("../assets/tzdata_zones.txt").lines().collect();
    ensure!(zones.len() == 598, "{} zones", zones.len());
    for name in ["UTC", "Factory", "US/Pacific", "Europe/Kyiv", "GMT+0"] {
        ensure!(zones.contains(&name), "{name} is not listed");
    }
    for name in zones {
        answer(name).map_err(|error| anyhow::anyhow!("{name}: {error}"))?;
    }
    for name in ["utc", "us/pacific", "posixrules", "localtime", "UTC\nGMT"] {
        let Err(error) = answer(name) else {
            anyhow::bail!("{name:?} was accepted");
        };
        ensure!(
            error.contains("nightly_repair_timezone must be a valid IANA timezone"),
            "{name:?}: {error}"
        );
    }
    Ok(())
}

/// The one-way waiver for a value Python's per-key path stores and the DaemonConfig field's own
/// limits refuse (#27173 fix list r4 addendum 2, security W1).
const FIELD_LIMIT_WAIVER: &str = "a1-config.per-key.field-limits";

#[test]
fn worker_queue_capacity_config_validation_is_strict_and_bounded() -> Result<()> {
    let key = "python_worker.queue_capacity";
    assert_eq!(activation_of(key), Some(Activation::RestartRequired));
    for value in ["1", "4", "64"] {
        assert_eq!(json::dumps(&validate_value(key, &parse(value)?)?), value);
    }
    for (value, reason) in [
        ("0", "Input should be greater than or equal to 1"),
        ("-1", "Input should be greater than or equal to 1"),
        ("65", "Input should be less than or equal to 64"),
        ("\"4\"", "Input should be a valid integer"),
    ] {
        let error = validate_value(key, &parse(value)?).expect_err("must be refused");
        assert_eq!(
            error.to_string(),
            format!("Invalid value for configuration key '{key}': {reason}"),
        );
    }
    Ok(())
}

#[test]
fn native_pool_share_config_validation_is_strict_and_bounded() -> Result<()> {
    let key = "database_concurrency.native_pool_share";
    assert_eq!(activation_of(key), Some(Activation::RestartRequired));
    for value in ["2", "3", "4294967295"] {
        assert_eq!(json::dumps(&validate_value(key, &parse(value)?)?), value);
    }
    for (value, reason) in [
        ("1", "Input should be greater than or equal to 2"),
        (
            "4294967296",
            "Input should be less than or equal to 4294967295",
        ),
        ("\"3\"", "Input should be a valid integer"),
        ("3.0", "Input should be a valid integer"),
    ] {
        let error = validate_value(key, &parse(value)?).expect_err("invalid share must be refused");
        assert_eq!(
            error.to_string(),
            format!("Invalid value for configuration key '{key}': {reason}"),
        );
    }
    Ok(())
}

#[test]
fn shell_pipe_drain_grace_config_is_strict_and_bounded() -> Result<()> {
    let key = "cron.shell_pipe_drain_grace_ms";
    assert_eq!(activation_of(key), Some(Activation::Live));
    for value in ["0", "50", "250"] {
        assert_eq!(json::dumps(&validate_value(key, &parse(value)?)?), value);
    }
    for (value, reason) in [
        ("-1", "Input should be greater than or equal to 0"),
        ("251", "Input should be less than or equal to 250"),
        ("\"50\"", "Input should be a valid integer"),
        ("50.0", "Input should be a valid integer"),
    ] {
        let error = validate_value(key, &parse(value)?).expect_err("invalid grace must be refused");
        assert_eq!(
            error.to_string(),
            format!("Invalid value for configuration key '{key}': {reason}"),
        );
    }
    Ok(())
}

#[test]
fn terminal_probe_timeout_is_live_and_bounded() -> Result<()> {
    let key = "hooks.terminal_probe_timeout_ms";
    assert_eq!(activation_of(key), Some(Activation::Live));
    for value in ["1", "100", "1000"] {
        assert_eq!(json::dumps(&validate_value(key, &parse(value)?)?), value);
    }
    for (value, reason) in [
        ("0", "Input should be greater than or equal to 1"),
        ("1001", "Input should be less than or equal to 1000"),
        ("null", "Input should be a valid integer"),
    ] {
        let error = validate_value(key, &parse(value)?).expect_err("invalid limit must be refused");
        assert_eq!(
            error.to_string(),
            format!("Invalid value for configuration key '{key}': {reason}"),
        );
    }
    Ok(())
}

#[test]
fn hub_backup_service_timings_are_live_positive_u32_seconds() -> Result<()> {
    for key in [
        "hub_backup.volume_stop_grace_seconds",
        "hub_backup.volume_restart_health_seconds",
    ] {
        assert_eq!(activation_of(key), Some(Activation::Live));
        for valid in ["1", "12", "51", "4294967295"] {
            assert_eq!(json::dumps(&validate_value(key, &parse(valid)?)?), valid);
        }
        for (invalid, reason) in [
            ("0", "Input should be greater than or equal to 1"),
            ("-1", "Input should be greater than or equal to 1"),
            (
                "4294967296",
                "Input should be less than or equal to 4294967295",
            ),
            ("1.25", "Input should be a valid integer"),
            ("\"45\"", "Input should be a valid integer"),
            ("true", "Input should be a valid integer"),
        ] {
            let error =
                validate_value(key, &parse(invalid)?).expect_err("invalid timing must be refused");
            assert_eq!(
                error.to_string(),
                format!("Invalid value for configuration key '{key}': {reason}"),
            );
        }
    }
    Ok(())
}

#[test]
fn per_key_core_cases_match_python() -> Result<()> {
    let corpus = corpus()?;
    let mut failures = Vec::new();
    for case in array(&corpus, "cases")? {
        let key = text(case, "key")?;
        let input = parse(text(case, "input")?)?;
        let answer = validate_value(key, &input);
        let field_limited = case.get("waiver").and_then(Value::as_str) == Some(FIELD_LIMIT_WAIVER);
        let matched = match (case.get("stored").and_then(Value::as_str), &answer) {
            // A waived case must refuse with exactly the derived text; Ok is a failure.
            (Some(_), Err(error)) if field_limited => error.to_string() == text(case, "error")?,
            (Some(stored), Ok(value)) if !field_limited => json::dumps(value) == stored,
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
fn pystr_case_mappings_match_python_on_every_code_point() -> Result<()> {
    let fixture: Value = serde_json::from_str(CASEFOLD).context("parse casefold_python.json")?;
    let recorded: BTreeSet<String> = array(&fixture, "d18")?
        .iter()
        .filter_map(|row| row.as_str().map(str::to_owned))
        .collect();
    for (name, mapping) in [
        ("folds", pystr::casefold as fn(&str) -> String),
        ("lowers", pystr::lower),
    ] {
        let python = fixture.get(name).and_then(Value::as_object).context(name)?;
        let mut mismatches = BTreeSet::new();
        for code in (0..=0x10FFFFu32).filter(|code| !(0xD800..=0xDFFF).contains(code)) {
            let character = char::from_u32(code).context("scalar value")?.to_string();
            let expected = python
                .get(&format!("{code:04X}"))
                .and_then(Value::as_str)
                .unwrap_or(&character);
            if mapping(&character) != expected {
                mismatches.insert(format!("{code:04X}"));
            }
        }
        ensure!(
            mismatches == recorded,
            "{name} mismatches not recorded as D18 rows: {mismatches:?}"
        );
    }
    Ok(())
}
