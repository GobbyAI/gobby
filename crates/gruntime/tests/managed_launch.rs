//! The native managed launch grant against Python's `runtime_grants/launch.py`: the rewrite's
//! refusals (`rewrite_managed_grant_file`, :67-85), the envelope's private modes
//! (`write_grant_file`, :28-64) and the launch envelope's run-scoped capability token
//! (`materialize_managed_launch` and `_issue_grant_capability`, :116-183).
//!
//! The rewrite inputs, refusals and launch grant come from the Python-generated
//! tests/runtime_grants/vectors/grant_rewrite.json. Failure messages never print the envelope,
//! which carries the synthetic secrets and token.

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, Permissions};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use gobby_core::capability_signing_key::{
    capability_signing_key_path, read_capability_signing_key,
};
use gobby_core::capability_token::classify_agent_token;
use gobby_runtime::managed::{
    LaunchError, LaunchRequest, materialize_managed_launch, rewrite_managed_grant_file,
};
use serde_json::Value;

use super::vectors_a1::{
    RewriteInputs, at, entries, grant_rewrite_vector, launch_grant, mode, signing_key, text,
    token_launch_bytes,
};

/// The refusal named `name` in the vector.
fn refusal<'a>(document: &'a Value, name: &str) -> Result<&'a Value> {
    document["refusals"]
        .as_array()
        .ok_or_else(|| anyhow!("the grant-rewrite vector lists its refusals"))?
        .iter()
        .find(|refusal| refusal["name"] == name)
        .ok_or_else(|| anyhow!("the grant-rewrite vector refuses {name}"))
}

/// A launch envelope holding the vector's token-carrying launch bytes in a 0700 directory, as
/// the generator's `write_grant_file` left it, with the file set to `file_mode`.
fn launch_envelope(work: &Path, name: &str, bytes: &str, file_mode: u32) -> Result<PathBuf> {
    let directory = work.join(name);
    DirBuilder::new().mode(0o700).create(&directory)?;
    let path = directory.join("grant.json");
    fs::write(&path, bytes)?;
    fs::set_permissions(&path, Permissions::from_mode(file_mode))?;
    Ok(path)
}

fn octal(text: &str) -> Result<u32> {
    let digits = text
        .strip_prefix("0o")
        .ok_or_else(|| anyhow!("a vector mode is Python's oct()"))?;
    Ok(u32::from_str_radix(digits, 8)?)
}

/// Python refuses before parsing when the envelope has any group or other mode bit
/// (launch.py:81-82), and leaves the file as it was.
#[test]
fn rewrite_refuses_group_or_other_mode() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let bytes = token_launch_bytes(&document)?;
    let key = signing_key(&document)?;
    let inputs = RewriteInputs::from_vector(&document)?;
    let work = tempfile::tempdir()?;
    for name in ["group_readable", "other_readable"] {
        let refusal = refusal(&document, name)?;
        let file_mode = text(refusal, "file_mode")?;
        let path = launch_envelope(work.path(), name, bytes, octal(file_mode)?)?;

        let refused = rewrite_managed_grant_file(
            &path,
            &inputs.rewrite(),
            Some(key.as_slice()),
            inputs.issued_at,
        );
        let refused = refused.as_ref().err();
        assert!(
            matches!(refused, Some(LaunchError::NotPrivate)),
            "{name}: Python refuses a non-private envelope (got {refused:?})"
        );
        assert_eq!(
            refused.map(ToString::to_string).as_deref(),
            Some(text(refusal, "message")?),
            "{name}: refusal message"
        );
        assert!(
            fs::read_to_string(&path).is_ok_and(|after| after == bytes),
            "{name}: the refused envelope is unchanged"
        );
        assert_eq!(
            mode(&path)?,
            file_mode,
            "{name}: the refused envelope keeps its mode"
        );
    }
    Ok(())
}

/// Python refuses a rewrite for any execution but the envelope principal's (launch.py:84-85),
/// and leaves the file as it was.
#[test]
fn rewrite_refuses_other_execution() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let bytes = token_launch_bytes(&document)?;
    let key = signing_key(&document)?;
    let refusal = refusal(&document, "other_execution")?;
    let mut inputs = RewriteInputs::from_vector(&document)?;
    inputs.managed_execution_id = text(refusal, "managed_execution_id")?.parse()?;
    let work = tempfile::tempdir()?;
    let path = launch_envelope(work.path(), "other_execution", bytes, 0o600)?;

    let refused = rewrite_managed_grant_file(
        &path,
        &inputs.rewrite(),
        Some(key.as_slice()),
        inputs.issued_at,
    );
    let refused = refused.as_ref().err();
    assert!(
        matches!(refused, Some(LaunchError::ExecutionMismatch)),
        "Python refuses another execution's envelope (got {refused:?})"
    );
    assert_eq!(
        refused.map(ToString::to_string).as_deref(),
        Some(text(refusal, "message")?),
        "refusal message"
    );
    assert!(
        fs::read_to_string(&path).is_ok_and(|after| after == bytes),
        "the refused envelope is unchanged"
    );
    assert_eq!(mode(&path)?, "0o600", "the refused envelope keeps its mode");
    Ok(())
}

/// `write_grant_file` makes the absent destination directory with `mkdir(mode=0o700,
/// parents=True)` and writes `grant.json` through a 0600 temp file renamed into place, so the
/// directory holds only the envelope. Missing parents take pathlib's default mode, so only the
/// leaf is held to 0700.
#[test]
fn grant_file_mode_0600_dirs_0700() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let grant = launch_grant(&document)?;
    let key = signing_key(&document)?;
    let work = tempfile::tempdir()?;
    let dest_dir = work.path().join("runtime").join("execution");

    let launched = materialize_managed_launch(&LaunchRequest {
        grant: &grant,
        dest_dir: &dest_dir,
        signing_key: &key,
        deadline_seconds: 3_000.0,
        now: at(grant.issued_at)?,
        home: work.path(),
        gobby_home: work.path(),
    });
    let grant_path = match launched {
        Ok(launch) => launch.grant_path,
        Err(error) => panic!("materialize_managed_launch must write the envelope: {error}"),
    };
    assert_eq!(grant_path, dest_dir.join("grant.json"), "envelope path");
    assert_eq!(mode(&grant_path)?, "0o600", "envelope file mode");
    assert_eq!(mode(&dest_dir)?, "0o700", "destination directory mode");
    assert_eq!(
        entries(&dest_dir)?,
        ["grant.json"],
        "destination directory entries"
    );
    Ok(())
}

/// `materialize_managed_launch`'s environment overlay and the agent-run capability token in the
/// envelope: `_issue_grant_capability` takes `max(1, int(deadline_seconds))`, and
/// `issue_agent_api_token` adds `ceil` of it and the 60-second grace to the clock's `iat`.
#[test]
fn launch_env_binds_run_token() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let grant = launch_grant(&document)?;
    let key = signing_key(&document)?;
    let work = tempfile::tempdir()?;
    let home = work.path().join("home");
    let gobby_home = work.path().join("gobby-home");
    DirBuilder::new().mode(0o700).create(&home)?;
    DirBuilder::new().mode(0o700).create(&gobby_home)?;
    let key_path = capability_signing_key_path(&gobby_home);
    fs::write(&key_path, &key)?;
    fs::set_permissions(&key_path, Permissions::from_mode(0o600))?;
    let dest_dir = work.path().join("execution");
    let now = grant.issued_at + 17;

    let launched = materialize_managed_launch(&LaunchRequest {
        grant: &grant,
        dest_dir: &dest_dir,
        signing_key: &key,
        deadline_seconds: 90.75,
        now: at(now)?,
        home: &home,
        gobby_home: &gobby_home,
    });
    let launch = match launched {
        Ok(launch) => launch,
        Err(error) => panic!("materialize_managed_launch must write the envelope: {error}"),
    };
    let principal = &grant.principal;
    let execution = principal
        .execution_id
        .clone()
        .ok_or_else(|| anyhow!("the vector grant names its execution"))?;
    let session = principal
        .session_id
        .clone()
        .ok_or_else(|| anyhow!("the vector grant names its session"))?;
    let path_text = |path: &Path| path.to_string_lossy().into_owned();
    let expected = BTreeMap::from([
        ("GOBBY_AGENT_RUN_ID".to_owned(), execution.clone()),
        (
            "GOBBY_HOME".to_owned(),
            path_text(&fs::canonicalize(&gobby_home)?),
        ),
        (
            "GOBBY_MANAGED_EXECUTION_BOOTSTRAP".to_owned(),
            path_text(&dest_dir.join("grant.json")),
        ),
        ("GOBBY_PROJECT_ID".to_owned(), principal.project_id.clone()),
        ("GOBBY_SESSION_ID".to_owned(), session.clone()),
        ("HOME".to_owned(), path_text(&fs::canonicalize(&home)?)),
    ]);
    assert_eq!(launch.env, expected, "the child's environment overlay");

    let envelope: Value = serde_json::from_str(&fs::read_to_string(&launch.grant_path)?)?;
    let token = envelope["managed_api_token"]
        .as_str()
        .ok_or_else(|| anyhow!("the envelope carries its capability token"))?;
    let verifying_key = read_capability_signing_key(&gobby_home)
        .map_err(|_| anyhow!("the test signing key reads back"))?;
    let claims = classify_agent_token(token, Some(&verifying_key), now)
        .map_err(|refusal| anyhow!("the envelope token verifies: {}", refusal.code()))?;
    assert_eq!(claims.kind.as_deref(), Some("agent_run"), "token kind");
    assert_eq!(
        claims.agent_run_id.as_deref(),
        Some(execution.as_str()),
        "token run"
    );
    assert_eq!(claims.managed_execution_id, None, "token execution owner");
    assert_eq!(claims.session_id, session, "token session");
    assert_eq!(claims.project_id, principal.project_id, "token project");
    assert_eq!(claims.machine_id, principal.machine_id, "token machine");
    assert_eq!(claims.iat, now, "token iat is the launch clock");
    assert_eq!(claims.exp, now + 90 + 60, "token exp");
    Ok(())
}
