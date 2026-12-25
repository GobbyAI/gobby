use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use gobby_core::config::exact_key_default;
use gobby_core::json::Json;
use serde_json::json;

#[path = "runtime_config_registry/render.rs"]
mod render;
#[path = "runtime_config_registry/source.rs"]
mod source;

use source::{JsonExt, REGENERATE, Registry, key};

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
