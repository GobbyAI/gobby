//! The native managed launch grant against Python's `runtime_grants/launch.py`: the rewrite's
//! refusals (`rewrite_managed_grant_file`, :67-85), the envelope's private modes
//! (`write_grant_file`, :28-64) and the launch envelope's run-scoped capability token
//! (`materialize_managed_launch` and `_issue_grant_capability`, :116-183).
//!
//! The rewrite inputs, refusals and launch grant come from the Python-generated
//! tests/runtime_grants/vectors/grant_rewrite.json. Failure messages never print the envelope,
//! which carries the synthetic secrets and token.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, Permissions};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use gobby_core::capability_signing_key::{
    capability_signing_key_path, read_capability_signing_key,
};
use gobby_core::capability_token::classify_agent_token;
use gobby_core::grant::{GrantBundle, PrincipalKind};
use gobby_runtime::managed::{
    LaunchError, LaunchRequest, materialize_managed_launch, rewrite_managed_grant_file,
    write_grant_file,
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

/// The vector's launch grant with its principal set to `kind`.
fn grant_of_kind(document: &Value, kind: PrincipalKind) -> Result<GrantBundle> {
    let mut grant = launch_grant(document)?;
    grant.principal.kind = kind;
    Ok(grant)
}

/// `_issue_grant_capability`'s `tool_chat` and `maintenance` arms (launch.py:151-171): the
/// execution owner claim, the kind, no agent-run grace on `max(1, int(deadline))`, the
/// maintenance session as the execution, and `GOBBY_MANAGED_EXECUTION_ID` in the overlay.
#[test]
fn launch_token_kinds_follow_principal() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let key = signing_key(&document)?;
    for kind in [PrincipalKind::ToolChat, PrincipalKind::Maintenance] {
        let mut grant = grant_of_kind(&document, kind)?;
        if kind == PrincipalKind::Maintenance {
            grant.principal.session_id = None;
        }
        let execution = grant
            .principal
            .execution_id
            .clone()
            .ok_or_else(|| anyhow!("the vector grant names its execution"))?;
        let work = tempfile::tempdir()?;
        let now = grant.issued_at + 5;
        let launch = materialize_managed_launch(&LaunchRequest {
            grant: &grant,
            dest_dir: &work.path().join("execution"),
            signing_key: &key,
            deadline_seconds: 0.4,
            now: at(now)?,
            home: work.path(),
            gobby_home: work.path(),
        })
        .map_err(|error| anyhow!("{kind:?}: the launch must be written: {error}"))?;
        assert_eq!(
            launch.env.get("GOBBY_MANAGED_EXECUTION_ID"),
            Some(&execution),
            "{kind:?}: execution owner in the overlay"
        );
        assert!(
            !launch.env.contains_key("GOBBY_AGENT_RUN_ID"),
            "{kind:?}: no agent-run owner"
        );
        assert_eq!(
            launch.env.contains_key("GOBBY_SESSION_ID"),
            kind == PrincipalKind::ToolChat,
            "{kind:?}: session in the overlay"
        );
        let envelope: Value = serde_json::from_str(&fs::read_to_string(&launch.grant_path)?)?;
        let token = envelope["managed_api_token"]
            .as_str()
            .ok_or_else(|| anyhow!("{kind:?}: the envelope carries its token"))?;
        let key_home = work.path().join("key-home");
        DirBuilder::new().mode(0o700).create(&key_home)?;
        let key_path = capability_signing_key_path(&key_home);
        fs::write(&key_path, &key)?;
        fs::set_permissions(&key_path, Permissions::from_mode(0o600))?;
        let verifying_key = read_capability_signing_key(&key_home)
            .map_err(|_| anyhow!("the test signing key reads back"))?;
        let claims = classify_agent_token(token, Some(&verifying_key), now)
            .map_err(|refusal| anyhow!("{kind:?}: the token verifies: {}", refusal.code()))?;
        let expected_kind = if kind == PrincipalKind::ToolChat {
            "tool_chat"
        } else {
            "maintenance"
        };
        assert_eq!(claims.kind.as_deref(), Some(expected_kind), "token kind");
        assert_eq!(
            claims.managed_execution_id.as_deref(),
            Some(execution.as_str()),
            "{kind:?}: token owner"
        );
        assert_eq!(claims.agent_run_id, None, "{kind:?}: no agent-run claim");
        if kind == PrincipalKind::Maintenance {
            assert_eq!(claims.session_id, execution, "maintenance session");
        }
        assert_eq!(
            claims.exp,
            now + 1,
            "{kind:?}: max(1, int(0.4)) with no grace"
        );
    }
    Ok(())
}

/// A principal missing the identity its token binds, or an empty signing key, refuses before
/// the destination directory is made (launch.py:124 runs before :125).
#[test]
fn launch_refusals_leave_no_directory() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let key = signing_key(&document)?;
    let mut tool_chat = grant_of_kind(&document, PrincipalKind::ToolChat)?;
    tool_chat.principal.session_id = None;
    let mut maintenance = grant_of_kind(&document, PrincipalKind::Maintenance)?;
    maintenance.principal.execution_id = None;
    let mut agent_run = launch_grant(&document)?;
    agent_run.principal.session_id = None;
    let whole = launch_grant(&document)?;
    let cases: [(&GrantBundle, &[u8], &str); 4] = [
        (
            &tool_chat,
            &key,
            "tool_chat grant is missing execution or session identity",
        ),
        (
            &maintenance,
            &key,
            "maintenance grant is missing execution identity",
        ),
        (
            &agent_run,
            &key,
            "agent_run grant is missing execution or session identity",
        ),
        (&whole, &[], "signing_key_unavailable"),
    ];
    for (grant, key, message) in cases {
        let work = tempfile::tempdir()?;
        let dest_dir = work.path().join("execution");
        let refused = materialize_managed_launch(&LaunchRequest {
            grant,
            dest_dir: &dest_dir,
            signing_key: key,
            deadline_seconds: 30.0,
            now: at(grant.issued_at)?,
            home: work.path(),
            gobby_home: work.path(),
        });
        assert_eq!(
            refused.as_ref().err().map(ToString::to_string).as_deref(),
            Some(message),
            "refusal message"
        );
        assert!(!dest_dir.exists(), "{message}: no directory is made");
    }
    Ok(())
}

/// An envelope with a token and no signing key refuses (launch.py:108-111) and stays as it was.
#[test]
fn rewrite_refuses_without_signing_key() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let bytes = token_launch_bytes(&document)?;
    let inputs = RewriteInputs::from_vector(&document)?;
    let work = tempfile::tempdir()?;
    let path = launch_envelope(work.path(), "no_key", bytes, 0o600)?;

    let refused = rewrite_managed_grant_file(&path, &inputs.rewrite(), None, inputs.issued_at);
    assert!(
        matches!(refused, Err(LaunchError::SigningKeyUnavailable)),
        "Python refuses a token envelope with no signing key"
    );
    let empty = rewrite_managed_grant_file(&path, &inputs.rewrite(), Some(&[]), inputs.issued_at);
    assert!(
        matches!(empty, Err(LaunchError::EmptySigningKey)),
        "Python refuses an empty signing key (local_token.py:269-270)"
    );
    assert!(
        fs::read_to_string(&path).is_ok_and(|after| after == bytes),
        "the refused envelope is unchanged"
    );
    Ok(())
}

/// `write_grant_file` re-dumps with `json.dumps`'s default `ensure_ascii=True` (launch.py:48):
/// non-ASCII and DEL are lowercase `\uXXXX` UTF-16 units.
#[test]
fn grant_file_escapes_non_ascii() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let mut grant = launch_grant(&document)?;
    grant.principal.project_id = "proj-\u{e9}\u{1f600}\u{7f}".to_owned();
    let work = tempfile::tempdir()?;
    let path = work.path().join("execution").join("grant.json");
    write_grant_file(&path, &grant, Some("t\u{e9}"))
        .map_err(|error| anyhow!("the grant must be written: {error}"))?;
    let written = fs::read_to_string(&path)?;
    assert!(written.is_ascii(), "the envelope is ASCII");
    // Each escape is spelled with a doubled backslash so the expected text is plain ASCII.
    assert!(
        written.contains("\"project_id\":\"proj-\\u00e9\\ud83d\\ude00\\u007f\""),
        "project id escaped as Python escapes it"
    );
    assert!(
        written.contains("\"managed_api_token\":\"t\\u00e9\""),
        "token escaped as Python escapes it"
    );
    assert!(written.ends_with("}\n"), "one trailing newline");
    Ok(())
}

/// A launch path that is not UTF-8 refuses as invalid data and leaves nothing behind (R44.4):
/// no directory, no `grant.json` and no `.grant-` temporary file. Python spells such a path
/// with surrogate escapes; the native env holds UTF-8 text, so it refuses before the write.
#[test]
fn launch_non_utf8_paths_refuse_before_writing() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let grant = launch_grant(&document)?;
    let key = signing_key(&document)?;
    let not_utf8 = OsStr::from_bytes(b"\xff-not-utf8");
    let mut failures = Vec::new();
    for case in ["dest_dir", "dest_dir_in_fresh_parent", "home", "gobby_home"] {
        let work = tempfile::tempdir()?;
        let odd = work.path().join(not_utf8);
        let dest_dir = match case {
            "dest_dir" => odd.clone(),
            "dest_dir_in_fresh_parent" => work.path().join("fresh").join(not_utf8),
            _ => work.path().join("execution"),
        };
        let home = if case == "home" { &odd } else { work.path() };
        let gobby_home = if case == "gobby_home" {
            &odd
        } else {
            work.path()
        };
        let refused = materialize_managed_launch(&LaunchRequest {
            grant: &grant,
            dest_dir: &dest_dir,
            signing_key: &key,
            deadline_seconds: 30.0,
            now: at(grant.issued_at)?,
            home,
            gobby_home,
        });
        if !matches!(refused, Err(LaunchError::Io(io::ErrorKind::InvalidData))) {
            failures.push(format!(
                "{case}: a non-UTF-8 launch path refuses as invalid data, got {:?}",
                refused.as_ref().err()
            ));
        }
        let left = entries(work.path())?;
        if !left.is_empty() {
            failures.push(format!(
                "{case}: the refusal leaves nothing behind, left {left:?}"
            ));
        }
    }
    assert_eq!(failures, Vec::<String>::new(), "non-UTF-8 launch paths");
    Ok(())
}

/// `HOME` and `GOBBY_HOME` are pathlib's non-strict `Path.resolve()` (launch.py:128-129, R44.6),
/// which is `os.path.realpath(strict=False)`: symbolic links resolve along the existing prefix,
/// through dangling and relative links, a missing name is kept as written, and `..` drops the
/// name resolved so far. Python's `Path.resolve()` gave each expected value on the same layout.
#[test]
fn launch_env_resolves_paths_like_pathlib() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let grant = launch_grant(&document)?;
    let key = signing_key(&document)?;
    let work = tempfile::tempdir()?;
    let real = work.path().join("real");
    fs::create_dir_all(real.join("inner"))?;
    symlink(&real, work.path().join("link"))?;
    symlink(real.join("inner"), work.path().join("nested"))?;
    symlink(real.join("absent"), work.path().join("dangling"))?;
    symlink("../real/inner/../absent", real.join("relative"))?;
    // The tempdir sits under a symbolic link on some hosts (macOS `/var`), so the expected
    // values hang off the canonical directory, as `os.path.realpath` spells it.
    let canonical = fs::canonicalize(&real)?;
    let cases = [
        ("link/missing", "missing"),
        ("nested/../missing", "missing"),
        ("link/gone/../other", "other"),
        ("dangling/leaf", "absent/leaf"),
        ("link/relative/leaf", "absent/leaf"),
    ];
    let mut failures = Vec::new();
    for (index, (raw, resolved)) in cases.into_iter().enumerate() {
        let path = work.path().join(raw);
        let launched = materialize_managed_launch(&LaunchRequest {
            grant: &grant,
            dest_dir: &work.path().join(format!("execution-{index}")),
            signing_key: &key,
            deadline_seconds: 30.0,
            now: at(grant.issued_at)?,
            home: &path,
            gobby_home: &path,
        })
        .map_err(|error| anyhow!("{raw}: the launch must succeed: {error}"))?;
        let expected = canonical.join(resolved);
        let expected = expected
            .to_str()
            .ok_or_else(|| anyhow!("the tempdir is UTF-8"))?;
        for key in ["HOME", "GOBBY_HOME"] {
            let got = launched.env.get(key).map(String::as_str);
            if got != Some(expected) {
                failures.push(format!(
                    "{raw}: {key} is {got:?}, Path.resolve() is {expected}"
                ));
            }
        }
    }
    assert_eq!(
        failures,
        Vec::<String>::new(),
        "launch paths resolve as Path.resolve()"
    );
    Ok(())
}

/// Python's launch `grant.json` reaches the native rewrite through rotation while Python runs
/// (R44.5): its exact launch bytes, with and without the capability token, are rewritten to
/// Python's `rewrite_managed_grant_file` bytes.
#[test]
fn rewrite_accepts_python_launch_envelopes() -> Result<()> {
    let document = grant_rewrite_vector()?;
    let key = signing_key(&document)?;
    let inputs = RewriteInputs::from_vector(&document)?;
    let cases = document["cases"]
        .as_array()
        .ok_or_else(|| anyhow!("the grant-rewrite vector lists its cases"))?;
    let names: Vec<&str> = cases
        .iter()
        .filter_map(|case| case["name"].as_str())
        .collect();
    assert_eq!(
        names,
        ["with_managed_api_token", "without_token"],
        "both launch envelopes"
    );
    for case in cases {
        let name = text(case, "name")?;
        let launch_bytes = text(case, "launch_bytes")?;
        let rewritten_bytes = text(case, "rewritten_bytes")?;
        let carries_token =
            serde_json::from_str::<Value>(launch_bytes)?["managed_api_token"].is_string();
        let work = tempfile::tempdir()?;
        let path = launch_envelope(
            work.path(),
            name,
            launch_bytes,
            octal(text(case, "launch_file_mode")?)?,
        )?;
        let rewritten = rewrite_managed_grant_file(
            &path,
            &inputs.rewrite(),
            carries_token.then_some(key.as_slice()),
            inputs.issued_at,
        )
        .map_err(|error| anyhow!("{name}: Python's launch envelope must be rewritten: {error}"))?;
        assert_eq!(rewritten, path, "{name}: rewritten grant path");
        assert!(
            fs::read_to_string(&path).is_ok_and(|bytes| bytes == rewritten_bytes),
            "{name}: rewritten grant.json bytes differ from Python's rewrite_managed_grant_file"
        );
    }
    Ok(())
}
