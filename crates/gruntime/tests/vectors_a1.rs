//! The native managed writers against the Python-generated A1 vectors
//! (tests/runtime_grants/vectors/, written by tests/runtime_grants/generate_a1_vectors.py and
//! held to Python's writers by tests/runtime_grants/test_a1_vectors.py).
//!
//! The vectors carry each password as the pilot-scan placeholder `@redacted:<name>@`, with the
//! value's UTF-8 bytes hex-encoded under `placeholder_values_hex`; the values are written back
//! (Python's `substituted`) before any byte comparison. Failure messages name the case and the
//! field, never a DSN or the bytes, which carry the synthetic passwords.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Result, anyhow};
use gobby_runtime::managed::{Bootstrap, materialize_bootstrap, scoped_dsn};
use serde_json::Value;
use uuid::Uuid;

use super::common::parse_iso_utc;

const BOOTSTRAP_VECTOR: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/runtime_grants/vectors/bootstrap_json.json"
));

fn hex_text(hex: &str) -> Result<String> {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16))
        .collect::<Result<Vec<u8>, _>>()?;
    Ok(String::from_utf8(bytes)?)
}

/// `generate_a1_vectors.substituted`: every string with each placeholder written back as its
/// recorded value, and the `placeholder_values_hex` key dropped.
fn substituted(document: &str) -> Result<Value> {
    let mut document: Value = serde_json::from_str(document)?;
    let values = document
        .as_object_mut()
        .and_then(|object| object.remove("placeholder_values_hex"))
        .ok_or_else(|| anyhow!("the vector records its placeholder values"))?;
    let mut replacements = Vec::new();
    for (name, hex) in values
        .as_object()
        .ok_or_else(|| anyhow!("placeholder values are an object"))?
    {
        let hex = hex
            .as_str()
            .ok_or_else(|| anyhow!("placeholder {name} is hex text"))?;
        replacements.push((format!("@redacted:{name}@"), hex_text(hex)?));
    }
    replacements.sort();
    restore(&mut document, &replacements);
    Ok(document)
}

fn restore(node: &mut Value, replacements: &[(String, String)]) {
    match node {
        Value::String(text) => {
            for (placeholder, value) in replacements {
                *text = text.replace(placeholder, value);
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| restore(item, replacements)),
        Value::Object(members) => members
            .values_mut()
            .for_each(|member| restore(member, replacements)),
        _ => {}
    }
}

fn text<'a>(case: &'a Value, field: &str) -> Result<&'a str> {
    case[field]
        .as_str()
        .ok_or_else(|| anyhow!("the vector case names its {field}"))
}

fn mode(path: &Path) -> Result<String> {
    Ok(format!(
        "0o{:o}",
        fs::metadata(path)?.permissions().mode() & 0o7777
    ))
}

/// Python's `_scoped_dsn` and `_materialize_bootstrap` (storage/managed_credentials.py:846-896)
/// over each vector's hub conninfo: the scoped DSN, the bootstrap bytes, its path under the
/// runtime root, the file and directory modes, and the execution directory's entries.
#[test]
fn bootstrap_json_bytes_equal() -> Result<()> {
    let document = substituted(BOOTSTRAP_VECTOR)?;
    let cases = document["cases"]
        .as_array()
        .ok_or_else(|| anyhow!("the bootstrap vector lists its cases"))?;
    assert_eq!(cases.len(), 2, "the bootstrap vector has two hub conninfos");
    for case in cases {
        let name = text(case, "name")?;
        let execution: Uuid = text(case, "managed_execution_id")?.parse()?;
        let role_name = text(case, "role_name")?;
        let generation = i32::try_from(
            case["credential_generation"]
                .as_i64()
                .ok_or_else(|| anyhow!("{name} names its generation"))?,
        )?;
        let expires_at = parse_iso_utc(text(case, "expires_at")?)
            .ok_or_else(|| anyhow!("{name} expires at a whole-second UTC instant"))?;
        let expected_dsn = text(case, "scoped_dsn")?;

        let dsn = scoped_dsn(
            text(case, "hub_conninfo")?,
            role_name,
            text(case, "password")?,
            execution,
        );
        assert!(
            dsn.as_ref().is_ok_and(|dsn| dsn == expected_dsn),
            "{name}: the scoped DSN differs from Python's _scoped_dsn (ok: {})",
            dsn.is_ok()
        );

        // A runtime root that does not exist yet, nested as the generator nests it.
        let work = tempfile::tempdir()?;
        let runtime_root = work.path().join("runtime").join("managed-executions");
        let written = materialize_bootstrap(
            &runtime_root,
            &Bootstrap {
                managed_execution_id: execution,
                role_name,
                credential_generation: generation,
                expires_at,
                scoped_dsn: expected_dsn,
            },
        );
        let path = match written {
            Ok(path) => path,
            Err(error) => {
                panic!("{name}: materialize_bootstrap must write Python's bootstrap.json: {error}")
            }
        };
        assert_eq!(
            path.strip_prefix(&runtime_root).ok(),
            Some(Path::new(text(case, "path")?)),
            "{name}: bootstrap path under the runtime root"
        );
        assert!(
            fs::read_to_string(&path)? == text(case, "bytes")?,
            "{name}: bootstrap.json bytes differ from Python's _materialize_bootstrap"
        );
        assert_eq!(mode(&path)?, text(case, "file_mode")?, "{name}: file mode");
        let execution_dir = path
            .parent()
            .ok_or_else(|| anyhow!("{name}: the bootstrap has a directory"))?;
        assert_eq!(
            mode(execution_dir)?,
            text(case, "execution_dir_mode")?,
            "{name}: execution directory mode"
        );
        assert_eq!(
            mode(&runtime_root)?,
            text(case, "runtime_root_mode")?,
            "{name}: runtime root mode"
        );
        let mut entries = fs::read_dir(execution_dir)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<String>>>()?;
        entries.sort();
        let expected: Vec<&str> = case["directory_entries"]
            .as_array()
            .ok_or_else(|| anyhow!("{name} lists the directory entries"))?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(entries, expected, "{name}: execution directory entries");
    }
    Ok(())
}
