use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use gobby_core::config::exact_key_default;
use gobby_core::json::Json;
use regex::Regex;
use serde_json::json;

#[path = "runtime_config_registry/docs.rs"]
mod docs;
#[path = "runtime_config_registry/render.rs"]
mod render;
#[path = "runtime_config_registry/source.rs"]
mod source;

use source::{JsonExt, REGENERATE, Registry, key};

#[test]
fn codex_thread_action_timeout_is_registered_with_bounds() -> Result<()> {
    let registry = Registry::load()?;
    let entry = registry
        .entries()
        .iter()
        .find(|entry| key(entry) == "hooks.codex_thread_action_timeout_ms")
        .context("missing Codex thread action timeout")?;
    assert_eq!(entry.at("default").index(), 5_000);
    let schema = entry.at("schema");
    assert_eq!(schema.at("type").text(), "int");
    assert_eq!(schema.at("ge").index(), 500);
    assert_eq!(schema.at("le").index(), 30_000);
    Ok(())
}

#[test]
fn native_hook_inbox_drain_timings_have_runtime_defaults() {
    let keys = [
        "hooks.hook_inbox_barrier_budget_seconds",
        "hooks.hook_inbox_barrier_hard_limit_seconds",
        "hooks.hook_inbox_barrier_poll_ms",
        "logging.allow_audit_drain_margin_seconds",
    ];
    assert_eq!(
        keys.map(|key| exact_key_default(key).cloned()),
        [
            Some(json!(5.0)),
            Some(json!(60.0)),
            Some(json!(50)),
            Some(json!(3))
        ]
    );
}

fn check_artifact(path: &Path, generated: &str) -> Result<()> {
    if std::env::var("UPDATE_GCORE_CONFIG_REGISTRY").as_deref() == Ok("1") {
        let directory = path.parent().context("artifact directory")?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        temporary.write_all(generated.as_bytes())?;
        temporary
            .persist(path)
            .with_context(|| format!("write {}", path.display()))?;
        return Ok(());
    }
    let current =
        fs::read(path).with_context(|| format!("read {}. {REGENERATE}", path.display()))?;
    let generated = generated.as_bytes();
    let first_difference = current
        .iter()
        .zip(generated)
        .position(|(a, b)| a != b)
        .unwrap_or(current.len().min(generated.len()));
    ensure!(
        current == generated,
        "{} differs at byte {first_difference} (checked in: {} bytes, generated: {} bytes). {REGENERATE}",
        path.display(),
        current.len(),
        generated.len()
    );
    Ok(())
}

#[test]
fn checkout_marker_registry_keeps_the_default_and_ceiling() -> Result<()> {
    let registry = Registry::load()?;
    let marker = registry
        .root
        .at("entries")
        .array()
        .iter()
        .find(|entry| key(entry) == "node_checkouts.marker_max_bytes")
        .context("checkout marker registry key")?;
    assert_eq!(marker.at("schema").at("le").index(), 8 * 1024 * 1024);
    assert_eq!(marker.at("default").index(), 1024 * 1024);
    Ok(())
}

#[cfg(feature = "route-family")]
#[test]
fn checkout_marker_limit_rejects_values_above_the_registry_ceiling() -> Result<()> {
    use gobby_core::admission::{NodeAdmissionReply, checkout_marker_limit};
    use serde_json::json;

    let maximum = 8 * 1024 * 1024;
    let mut admitted = json!({
        "admitted": true,
        "class": "A",
        "user_id": null,
        "project_id": "project",
        "session_id": null,
        "machine_id": "machine",
        "checkout": {"root_path": std::env::current_dir()?, "marker_max_bytes": maximum},
    });
    assert!(checkout_marker_limit(&admitted["checkout"]["marker_max_bytes"]).is_some());
    assert!(matches!(
        NodeAdmissionReply::decode(&serde_json::to_vec(&admitted)?),
        Some(NodeAdmissionReply::Admitted(_))
    ));

    admitted["checkout"]["marker_max_bytes"] = json!(maximum + 1);
    assert_eq!(
        checkout_marker_limit(&admitted["checkout"]["marker_max_bytes"]),
        None
    );
    assert_eq!(
        NodeAdmissionReply::decode(&serde_json::to_vec(&admitted)?),
        None
    );
    Ok(())
}

#[test]
fn registry_source_is_canonical() -> Result<()> {
    let registry = Registry::load()?;
    registry.validate()?;
    let invalid = registry.root.at("invalidText").array();
    let units = invalid[0]
        .array()
        .iter()
        .map(|unit| u16::try_from(unit.index()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(
        units,
        [0xd800],
        "preserve the lone surrogate test vector. {REGENERATE}"
    );
    assert!(
        String::from_utf16(&units).is_err(),
        "the invalid vector must remain invalid UTF-16. {REGENERATE}"
    );
    check_artifact(&Registry::path(), &render::registry(&registry))
}

#[test]
fn generated_contract_matches_checked_in_bytes() -> Result<()> {
    let registry = Registry::load()?;
    registry.validate()?;
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/config/runtime_config_contract.json");
    check_artifact(&path, &render::contract(&registry))
}

#[test]
fn generated_validation_carrier_matches_checked_in_bytes() -> Result<()> {
    let registry = Registry::load()?;
    registry.validate()?;
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../gruntime/assets/runtime_config_validation.json");
    check_artifact(&path, &render::carrier(&registry))
}

#[test]
fn generated_web_codec_vectors_match_checked_in_bytes() -> Result<()> {
    let registry = Registry::load()?;
    registry.validate()?;
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../web/src/api/runtimeConfigCodecVectors.gen.ts");
    check_artifact(&path, &render::web_codec_vectors(&registry)?)
}

#[test]
fn generated_key_reference_matches_checked_in_bytes() -> Result<()> {
    let registry = Registry::load()?;
    registry.validate()?;
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/guides/configuration-keys.md");
    let page = docs::page(&registry);
    assert!(page.starts_with("# Configuration key reference\n"));
    check_artifact(&path, &page)
}

#[test]
fn audit_registration_claims_match_registry() -> Result<()> {
    let registry = Registry::load()?;
    let contract = Json::parse(&render::contract(&registry)).expect("contract is JSON");
    let registered: Vec<_> = contract.at("exactKeys").array().iter().map(key).collect();
    let audit = include_str!("../../../docs/audits/configuration-audit.md");
    check_audit_registration_claims(audit, &registered)
}

#[test]
fn audit_registration_check_refuses_conflicts_and_invalid_retirements() -> Result<()> {
    let retired = "| auth.username | Retired by account-identity-cutover | — | — | — | — | — |";
    let valid = "| feature.limit | Registered runtime configuration | — | — | — | — | — |";
    let contradictory = "| feature.limit | Not in the registry | — | — | — | — | — |";
    let reworded = concat!(
        "| feature.limit | Auth service; outside the runtime configuration registry | ",
        "— | — | — | — | — |",
    );
    let wrong_retirement = "| auth.username | Still in use | — | — | — | — | — |";
    let registered = ["feature.limit"];

    check_audit_registration_claims(&format!("{retired}\n{valid}"), &registered)?;

    for (audit, keys, expected) in [
        (
            format!("{retired}\n{valid}\n{valid}"),
            registered.as_slice(),
            "duplicate audit row for feature.limit",
        ),
        (
            format!("{retired}\n{contradictory}"),
            registered.as_slice(),
            "registered key feature.limit",
        ),
        (
            format!("{retired}\n{reworded}"),
            registered.as_slice(),
            "registered key feature.limit",
        ),
        (
            valid.to_owned(),
            registered.as_slice(),
            "missing retired audit row for auth.username",
        ),
        (
            wrong_retirement.to_owned(),
            registered.as_slice(),
            "auth.username is not marked retired",
        ),
        (
            retired.to_owned(),
            ["auth.username"].as_slice(),
            "auth.username is registered",
        ),
    ] {
        let error = check_audit_registration_claims(&audit, keys)
            .expect_err("invalid audit row must fail the registration check");
        assert!(error.to_string().contains(expected), "{error:#}");
    }
    Ok(())
}

fn check_audit_registration_claims(audit: &str, registered: &[&str]) -> Result<()> {
    const RETIRED_KEY: &str = "auth.username";
    let mut claims = BTreeMap::new();
    for line in audit.lines().filter(|line| line.starts_with("| ")) {
        let columns: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
        if let [key, claim, _, _, _, _, _] = columns.as_slice() {
            ensure!(
                claims.insert(*key, *claim).is_none(),
                "duplicate audit row for {key}"
            );
        }
    }

    ensure!(
        !registered.contains(&RETIRED_KEY),
        "{RETIRED_KEY} is registered"
    );
    let retirement = claims
        .get(RETIRED_KEY)
        .context("missing retired audit row for auth.username")?;
    ensure!(
        retirement.starts_with("Retired by account-identity-cutover"),
        "{RETIRED_KEY} is not marked retired: {retirement}"
    );

    let unregistered_claim = Regex::new(concat!(
        r"(?i)(?:",
        r"\b(?:not|never|no longer)\b.{0,64}\b(?:registered|registry)\b",
        r"|\b(?:unregistered|absent|excluded|missing|outside)\b.{0,64}",
        r"\b(?:registry|registered|runtime config(?:uration)?)\b",
        r"|\b(?:registry|registered)\b.{0,64}\b(?:does not|doesn't|not)\b",
        r")",
    ))?;
    for key in registered {
        if let Some(claim) = claims.get(key) {
            ensure!(
                !unregistered_claim.is_match(claim),
                "registered key {key} has a contradictory audit claim: {claim}"
            );
        }
    }
    Ok(())
}

#[test]
fn key_reference_covers_the_contract_projection() -> Result<()> {
    let registry = Registry::load()?;
    let contract = Json::parse(&render::contract(&registry)).expect("contract is JSON");
    let page = docs::page(&registry);
    let (exact, patterns) = page
        .split_once("\n## Key patterns\n")
        .context("key patterns section")?;
    let row_keys = |section: &str| {
        section
            .lines()
            .filter_map(|line| line.strip_prefix("| `"))
            .filter_map(|row| row.split_once("` | ").map(|(name, _)| name.to_owned()))
            .fold(BTreeMap::new(), |mut counts, name| {
                *counts.entry(name).or_insert(0) += 1;
                counts
            })
    };
    for (section, member, name) in [
        (exact, "exactKeys", "key"),
        (patterns, "patterns", "pattern"),
    ] {
        let keys = contract
            .at(member)
            .array()
            .iter()
            .map(|entry| (entry.at(name).text().to_owned(), 1))
            .collect();
        assert_eq!(row_keys(section), keys, "{member}");
    }
    for entry in contract.at("exactKeys").array() {
        if entry.at("secrecy").text() != "none" {
            let prefix = format!("| `{}` | ", entry.at("key").text());
            let row = exact
                .lines()
                .find(|line| line.starts_with(&prefix))
                .context("secret row")?;
            assert!(row.contains(" | (secret reference) | "), "{prefix}");
        }
    }
    Ok(())
}

#[test]
fn key_reference_cells_render_each_node_kind() -> Result<()> {
    let cases = [
        (
            r#"{"type":"literal","expected":["first",2]}"#,
            "`\"first\"`, `2`",
        ),
        (
            r#"{"type":"enum","members":["on","off"]}"#,
            "`\"on\"`, `\"off\"`",
        ),
        (r#"{"type":"int","ge":1,"lt":9}"#, "≥ `1`, < `9`"),
        (r#"{"type":"float","gt":0.5,"le":1.5}"#, "> `0.5`, ≤ `1.5`"),
        (
            r#"{"type":"str","min_length":1,"max_length":7,"pattern":"a|b"}"#,
            "length ≥ `1`, length ≤ `7`, pattern `\"a\\|b\"`",
        ),
        (
            r#"{"type":"default","schema":{"type":"nullable","schema":{"type":"union","choices":[{"schema":{"type":"literal","expected":[1]}},{"schema":{"type":"literal","expected":[2]}}]}}}"#,
            "`1` or `2` or null",
        ),
        (
            r#"{"type":"function-after","function":{"name":"private_validator"},"schema":{"type":"int","ge":0}}"#,
            "≥ `0` plus a custom validation rule",
        ),
        (r#"{"type":"list"}"#, "—"),
    ];
    let mut entries = Vec::new();
    for (index, (schema, _)) in cases.iter().enumerate() {
        let source = format!(
            r#"{{"key":"sample.item{index}","namespace":"sample","type":"string","activation":"live","visibility":"public","machineExport":false,"secrecy":"none","pattern":false,"description":"first|second\nline","schema":{schema},"fields":[],"sourcePath":null}}"#,
        );
        entries.push(Json::parse(&source).expect("synthetic schema row"));
    }
    entries.extend([
        Json::parse(r#"{"key":"sample.object","namespace":"sample","type":"object","activation":"live","visibility":"public","machineExport":false,"secrecy":"none","pattern":false,"description":"Object","default":"a`b","schema":{"type":"dict"},"fields":[{"name":"name"},{"name":"role"}],"sourcePath":null}"#)
            .expect("synthetic object row"),
        Json::parse(r#"{"key":"sample.secret","namespace":"sample","type":"string","activation":"live","visibility":"machine","machineExport":false,"secrecy":"reference","pattern":false,"description":"Secret","default":"NeverPublishThisFixture","schema":{"type":"str"},"fields":[],"sourcePath":null}"#)
            .expect("synthetic secret row"),
        Json::parse(r#"{"key":"sample.{name}","namespace":"sample","type":"string","activation":"live","visibility":"restricted","machineExport":true,"secrecy":"none","pattern":true,"description":"Pattern","schema":{"type":"str"},"fields":[],"sourcePath":null}"#)
            .expect("synthetic pattern row"),
    ]);
    let registry = Registry {
        root: Json::Object(vec![("entries".into(), Json::Array(entries))]),
    };
    let page = docs::page(&registry);
    let rows: Vec<_> = page.lines().collect();
    let mut missing = Vec::new();
    for (index, (_, allowed)) in cases.iter().enumerate() {
        let expected = format!(
            "| `sample.item{index}` | `string` | (none) | {allowed} | live | public | first\\|second line |"
        );
        if !rows.contains(&expected.as_str()) {
            missing.push(expected);
        }
    }
    for expected in [
        r#"| `sample.object` | `object` | ``"a`b"`` | `name`, `role` | live | public | Object |"#,
        "| `sample.secret` | `string` | (secret reference) | — | live | machine | Secret |",
        "| `sample.{name}` | `name` | `string` | — | live | restricted | Pattern |",
    ] {
        if !rows.contains(&expected) {
            missing.push(expected.into());
        }
    }
    assert!(missing.is_empty(), "missing expected rows: {missing:#?}");
    assert!(!page.contains("NeverPublishThisFixture"));
    assert!(!page.contains("private_validator"));
    Ok(())
}

fn change(entry: &mut Json, name: &str, replacement: Json) {
    let Json::Object(items) = entry else {
        panic!("fixture entry must be an object")
    };
    let (_, value) = items
        .iter_mut()
        .find(|(member, _)| member == name)
        .expect("fixture member");
    *value = replacement;
}

fn append_mutated(registry: &Registry, original: &str, edit: impl FnOnce(&mut Json)) -> Registry {
    let mut root = registry.root.clone();
    let Json::Object(members) = &mut root else {
        panic!("fixture registry must be an object")
    };
    let (_, Json::Array(entries)) = members
        .iter_mut()
        .find(|(name, _)| name == "entries")
        .expect("fixture entries")
    else {
        panic!("fixture entries must be an array")
    };
    let mut added = entries
        .iter()
        .find(|entry| key(entry) == original)
        .expect("fixture key")
        .clone();
    let sequence = entries
        .iter()
        .map(|entry| entry.at("seq").index())
        .max()
        .expect("fixture sequence")
        + 1;
    change(&mut added, "seq", Json::Int(sequence.to_string()));
    edit(&mut added);
    entries.push(added);
    Registry { root }
}

fn reject(registry: Registry, key: &str, reason: &str) {
    let diagnostic = registry
        .validate()
        .expect_err("invalid registry must fail")
        .to_string();
    assert!(
        diagnostic.contains(key) && diagnostic.contains(reason) && diagnostic.contains(REGENERATE),
        "expected {key}: {reason}, got {diagnostic}"
    );
}

#[test]
fn registry_invariants_hold() -> Result<()> {
    let registry = Registry::load()?;
    registry.validate()?;
    let simple = "daemon_health_check_interval";
    let pattern = "hooks.additional_context_limits.{provider}";
    let text = |s: &str| Json::Str(s.into());
    reject(
        append_mutated(&registry, simple, |_| {}),
        simple,
        "duplicate exact key",
    );
    reject(
        append_mutated(&registry, simple, |e| {
            change(e, "key", text("hooks.additional_context_limits.example"))
        }),
        "hooks.additional_context_limits.example",
        "matches pattern",
    );
    reject(
        append_mutated(&registry, pattern, |e| {
            change(e, "key", text("hooks.additional_context_limits.{other}"))
        }),
        "hooks.additional_context_limits.{other}",
        "overlaps pattern",
    );
    for (name, reason) in [
        ("daemon_port", "bootstrap path"),
        ("auth.api_token_hash", "removed key"),
        ("memory_usefulness.example", "removed section"),
    ] {
        reject(
            append_mutated(&registry, simple, |e| change(e, "key", text(name))),
            name,
            reason,
        );
    }
    for (name, visibility, secrecy, export, reason) in [
        (
            "fixture.restricted",
            "restricted",
            "none",
            true,
            "restricted entry",
        ),
        (
            "fixture.secret_machine",
            "machine",
            "reference",
            false,
            "secret-bearing entry",
        ),
        (
            "fixture.secret_export",
            "public",
            "reference",
            true,
            "secret-bearing entry",
        ),
        (
            "fixture.payload",
            "public",
            "payload",
            false,
            "payload secrecy",
        ),
    ] {
        reject(
            append_mutated(&registry, simple, |e| {
                change(e, "key", text(name));
                change(e, "visibility", text(visibility));
                change(e, "secrecy", text(secrecy));
                change(e, "machineExport", Json::Bool(export));
            }),
            name,
            reason,
        );
    }
    let structured = "voice.openai_compatible_audio";
    reject(
        append_mutated(&registry, structured, |entry| {
            change(entry, "key", text("fixture.identity"));
            let mut edited = source::fields(entry).to_vec();
            for field in &mut edited {
                change(field, "identity", Json::Bool(false));
            }
            change(entry, "fields", Json::Array(edited));
        }),
        "fixture.identity",
        "exactly one identity field",
    );
    reject(
        append_mutated(&registry, simple, |e| {
            change(e, "key", text("fixture.type"));
            change(e, "type", text("string"));
        }),
        "fixture.type",
        "declared type",
    );
    reject(
        append_mutated(&registry, simple, |e| {
            change(e, "key", text("fixture.default"));
            change(e, "default", text("invalid"));
        }),
        "fixture.default",
        "default disagrees",
    );
    Ok(())
}
