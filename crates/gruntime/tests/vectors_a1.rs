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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use gobby_core::admission::AgentClaims;
use gobby_core::grant::GrantBundle;
use gobby_core::grant::presentation::signature_matches;
use gobby_runtime::managed::{
    Bootstrap, GrantRewrite, LaunchRequest, materialize_bootstrap, materialize_managed_launch,
    rewrite_managed_grant_file, scoped_dsn, write_grant_file,
};
use gobby_runtime::notice::{CapabilityExpiryNotice, HubNotice};
use serde_json::Value;
use uuid::Uuid;

use super::common::{database_case, parse_iso_utc, pool};
use super::renewal::notices;

const NOTICE_VECTOR: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/runtime_grants/vectors/capability_expiry_notice.json"
));

const BOOTSTRAP_VECTOR: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/runtime_grants/vectors/bootstrap_json.json"
));

pub(super) const GRANT_REWRITE_VECTOR: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/runtime_grants/vectors/grant_rewrite.json"
));

fn hex_bytes(hex: &str) -> Result<Vec<u8>> {
    Ok((0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16))
        .collect::<Result<Vec<u8>, _>>()?)
}

fn hex_text(hex: &str) -> Result<String> {
    Ok(String::from_utf8(hex_bytes(hex)?)?)
}

/// `generate_a1_vectors.substituted`: every string with each placeholder written back as its
/// recorded value, and the `placeholder_values_hex` key dropped.
pub(super) fn substituted(document: &str) -> Result<Value> {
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

pub(super) fn text<'a>(case: &'a Value, field: &str) -> Result<&'a str> {
    case[field]
        .as_str()
        .ok_or_else(|| anyhow!("the vector case names its {field}"))
}

fn integer(case: &Value, field: &str) -> Result<i64> {
    case[field]
        .as_i64()
        .ok_or_else(|| anyhow!("the vector case names its {field}"))
}

pub(super) fn mode(path: &Path) -> Result<String> {
    Ok(format!(
        "0o{:o}",
        fs::metadata(path)?.permissions().mode() & 0o7777
    ))
}

/// The sorted entry names of `directory`.
pub(super) fn entries(directory: &Path) -> Result<Vec<String>> {
    let mut entries = fs::read_dir(directory)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<String>>>()?;
    entries.sort();
    Ok(entries)
}

/// The Unix instant `seconds`.
pub(super) fn at(seconds: i64) -> Result<SystemTime> {
    Ok(UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds)?))
}

/// The substituted grant-rewrite vector.
pub(super) fn grant_rewrite_vector() -> Result<Value> {
    substituted(GRANT_REWRITE_VECTOR)
}

/// The vector's launch grant: the `without_token` launch bytes, whose envelope carries no
/// `managed_api_token`, as the signed grant `_launch_grant` built.
pub(super) fn launch_grant(document: &Value) -> Result<GrantBundle> {
    let case = cases(document)?
        .iter()
        .find(|case| case["name"] == "without_token")
        .ok_or_else(|| anyhow!("the grant-rewrite vector has a case without a token"))?;
    Ok(serde_json::from_str(text(case, "launch_bytes")?)?)
}

/// The launch bytes of the case whose envelope carries the launch capability token.
pub(super) fn token_launch_bytes(document: &Value) -> Result<&str> {
    let case = cases(document)?
        .iter()
        .find(|case| case["name"] == "with_managed_api_token")
        .ok_or_else(|| anyhow!("the grant-rewrite vector has a case with a token"))?;
    text(case, "launch_bytes")
}

fn cases(document: &Value) -> Result<&Vec<Value>> {
    document["cases"]
        .as_array()
        .ok_or_else(|| anyhow!("the grant-rewrite vector lists its cases"))
}

/// The vector's capability signing key.
pub(super) fn signing_key(document: &Value) -> Result<Vec<u8>> {
    hex_bytes(text(document, "signing_key_hex")?)
}

/// `RewriteInputs`, owned, with the execution identity the rewrite is asked for.
pub(super) struct RewriteInputs {
    pub managed_execution_id: Uuid,
    scoped_dsn: String,
    role_name: String,
    credential_generation: i32,
    pub issued_at: SystemTime,
    expires_at: SystemTime,
    deployment_token: String,
    fencing_epoch: i64,
    signing_secret: String,
}

impl RewriteInputs {
    pub(super) fn from_vector(document: &Value) -> Result<Self> {
        let inputs = &document["rewrite_inputs"];
        Ok(Self {
            managed_execution_id: text(inputs, "managed_execution_id")?.parse()?,
            scoped_dsn: text(inputs, "scoped_dsn")?.to_owned(),
            role_name: text(inputs, "role_name")?.to_owned(),
            credential_generation: i32::try_from(integer(inputs, "credential_generation")?)?,
            issued_at: at(integer(inputs, "issued_at")?)?,
            expires_at: at(integer(inputs, "expires_at")?)?,
            deployment_token: text(inputs, "deployment_token")?.to_owned(),
            fencing_epoch: integer(inputs, "fencing_epoch")?,
            signing_secret: text(inputs, "signing_secret")?.to_owned(),
        })
    }

    pub(super) fn rewrite(&self) -> GrantRewrite<'_> {
        GrantRewrite {
            managed_execution_id: self.managed_execution_id,
            scoped_dsn: &self.scoped_dsn,
            role_name: &self.role_name,
            credential_generation: self.credential_generation,
            issued_at: self.issued_at,
            expires_at: self.expires_at,
            deployment_token: &self.deployment_token,
            fencing_epoch: self.fencing_epoch,
            signing_secret: &self.signing_secret,
        }
    }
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

/// Python's `write_grant_file`, `materialize_managed_launch` and `rewrite_managed_grant_file`
/// (runtime_grants/launch.py:28-146) over the vector's launch grant: the launch envelope's bytes
/// with and without the run-scoped capability token, the successor envelope's bytes, the file
/// and directory modes, and the directory's entries. Each token clock is the vector's: the launch
/// grant's `issued_at` for the launch token, the rewrite's `issued_at` for its successor.
#[test]
fn grant_rewrite_bytes_equal() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let grant = launch_grant(&document)?;
    assert!(
        signature_matches(&grant, text(&document, "launch_signing_secret")?.as_bytes()),
        "the vector's launch grant carries its launch signature"
    );
    let key = signing_key(&document)?;
    let deadline_seconds = document["launch_token_ttl_seconds"]
        .as_f64()
        .ok_or_else(|| anyhow!("the vector names its launch token TTL"))?;
    let inputs = RewriteInputs::from_vector(&document)?;
    let cases = cases(&document)?;
    assert_eq!(
        cases.len(),
        2,
        "the grant-rewrite vector has two launch envelopes"
    );
    for case in cases {
        let name = text(case, "name")?;
        let launch_bytes = text(case, "launch_bytes")?;
        let carries_token =
            serde_json::from_str::<Value>(launch_bytes)?["managed_api_token"].is_string();
        let work = tempfile::tempdir()?;
        let dest_dir = work.path().join(name);
        let path = dest_dir.join("grant.json");

        let written = if carries_token {
            materialize_managed_launch(&LaunchRequest {
                grant: &grant,
                dest_dir: &dest_dir,
                signing_key: &key,
                deadline_seconds,
                now: at(grant.issued_at)?,
                home: work.path(),
                gobby_home: work.path(),
            })
            .map(|launch| launch.grant_path)
        } else {
            write_grant_file(&path, &grant, None)
        };
        match written {
            Ok(written) => assert_eq!(written, path, "{name}: launch grant path"),
            Err(error) => {
                panic!(
                    "{name}: the launch grant must be written as Python's write_grant_file writes it: {error}"
                )
            }
        }
        assert!(
            fs::read_to_string(&path).is_ok_and(|bytes| bytes == launch_bytes),
            "{name}: launch grant.json bytes differ from Python's write_grant_file"
        );
        assert_eq!(
            mode(&path)?,
            text(case, "launch_file_mode")?,
            "{name}: launch file mode"
        );
        assert_eq!(
            mode(&dest_dir)?,
            text(case, "launch_dir_mode")?,
            "{name}: launch directory mode"
        );

        // Python reads the signing key only for an envelope that carries a token.
        let rewritten = rewrite_managed_grant_file(
            &path,
            &inputs.rewrite(),
            carries_token.then_some(key.as_slice()),
            inputs.issued_at,
        );
        match rewritten {
            Ok(rewritten) => assert_eq!(rewritten, path, "{name}: rewritten grant path"),
            Err(error) => {
                panic!(
                    "{name}: the launch grant must be rewritten as Python's rewrite_managed_grant_file rewrites it: {error}"
                )
            }
        }
        let rewritten_bytes = text(case, "rewritten_bytes")?;
        assert!(
            fs::read_to_string(&path).is_ok_and(|bytes| bytes == rewritten_bytes),
            "{name}: rewritten grant.json bytes differ from Python's rewrite_managed_grant_file"
        );
        assert_eq!(
            mode(&path)?,
            text(case, "rewritten_file_mode")?,
            "{name}: rewritten file mode"
        );
        let expected: Vec<&str> = case["directory_entries"]
            .as_array()
            .ok_or_else(|| anyhow!("{name} lists the directory entries"))?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            entries(&dest_dir)?,
            expected,
            "{name}: launch directory entries"
        );
    }
    Ok(())
}

/// Every message row after each of Python's `_report_capability_expiry` calls, in the vector's
/// order: no run claimed, a run that does not exist, the first report, and the same report again.
#[tokio::test]
async fn capability_expiry_notice_row_byte_equal() -> Result<()> {
    database_case(async |db| {
        let vector: Value = serde_json::from_str(NOTICE_VECTOR)?;
        let [child, parent, run] = ["child_session_id", "parent_session_id", "agent_run_id"]
            .map(|field| text(&vector, field).and_then(|id| Ok(Uuid::parse_str(id)?)));
        let (child, parent, run) = (child?, parent?, run?);
        let (machine, project) = (Uuid::new_v4(), Uuid::new_v4());
        db.seed_machine(machine).await?;
        db.seed_project(project).await?;
        db.seed_managed_owner(machine, project, parent, run).await?;
        db.seed_managed_owner(machine, project, child, Uuid::new_v4())
            .await?;
        let notice = HubNotice::new(pool(&db.url)?);

        let mut actual = Vec::new();
        let mut expected = Vec::new();
        for case in vector["calls"]
            .as_array()
            .ok_or_else(|| anyhow!("the notice vector has no calls"))?
        {
            let exp = integer(&vector, "claims_exp")?;
            notice
                .report(&AgentClaims {
                    kind: "agent_run".into(),
                    session_id: child.to_string(),
                    project_id: project.to_string(),
                    machine_id: machine.to_string(),
                    agent_run_id: case["agent_run_id"].as_str().map(str::to_owned),
                    managed_execution_id: None,
                    iat: exp - 3600,
                    exp,
                })
                .await;
            actual.push((&case["name"], Value::Array(notices(db).await?)));
            expected.push((&case["name"], case["rows"].clone()));
        }
        assert_eq!(actual, expected);
        Ok(())
    })
    .await
}
