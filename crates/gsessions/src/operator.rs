//! The operator's approval of unowned dirty paths, ported from Python's
//! `record_dirty_path_approval` in `workflows/dirty_edit_grants.py`.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use chrono::Utc;
use gobby_core::admission::py_strip;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::mutate_in;
use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};
use uuid::Uuid;

use crate::http::resolve_path;
use crate::model::{TERMINAL_OWNER_STATUSES, isoformat};
use crate::variables::string_repr;

const APPROVALS: &str = "operator_dirty_path_approvals";
const CALLS: &str = "worktree_shell_calls";
const OVERLAPS: &str = "worktree_shell_overlaps";

pub(crate) struct Approval {
    pub checkout_root: String,
    pub paths: Vec<String>,
    pub reason: String,
    /// The verified user and key.
    pub approved_by: String,
}

/// Each approved path with the digest of its content, or none for an absent file.
type Fingerprints = BTreeMap<String, Option<String>>;

/// Approves exact paths for one session, replacing its approval for that checkout, and
/// releases what keeps those paths foreign. A request Python refuses is `Validation`.
pub(crate) async fn approve_dirty_paths(
    pool: &Pool,
    machine_id: Uuid,
    session_id: Uuid,
    approval: Approval,
) -> Result<Value, DomainError> {
    let invalid = |message: String| DomainError::new(DomainErrorClass::Validation, message);
    let Approval {
        checkout_root,
        paths,
        reason,
        approved_by,
    } = approval;
    let reason = py_strip(&reason);
    if reason.is_empty() {
        return Err(invalid(
            "Give the reason for releasing these paths.".to_owned(),
        ));
    }
    let (root, fingerprints) =
        tokio::task::spawn_blocking(move || fingerprints(&checkout_root, &paths))
            .await
            .map_err(DomainError::internal)?
            .map_err(invalid)?;
    let released = release_ended_owner_calls(pool, machine_id, &root, &fingerprints).await?;
    let cleared = pool
        .transaction(None, async |txn| {
            mutate_in(
                txn,
                session_id,
                &[APPROVALS, OVERLAPS],
                false,
                |variables| {
                    let cleared = clear_overlaps(variables, &root, &fingerprints);
                    let mut approvals = object(variables.get(APPROVALS));
                    approvals.insert(
                        root.clone(),
                        json!({
                            "paths": fingerprints,
                            "approved_by": approved_by,
                            "approved_at": isoformat(&Utc::now()),
                            "reason": reason,
                            "cleared_overlaps": cleared,
                            "released_calls": released,
                        }),
                    );
                    variables.insert(APPROVALS.to_owned(), Value::Object(approvals));
                    (cleared, true)
                },
            )
            .await
        })
        .await
        .map_err(DomainError::internal)?;
    Ok(json!({
        "session_id": session_id,
        "approvals": fingerprints,
        "cleared_overlaps": cleared,
        "released_calls": released,
    }))
}

fn object(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Drops the approved paths from the session's overlap record for the checkout, and returns
/// those it held.
fn clear_overlaps(
    variables: &mut Map<String, Value>,
    root: &str,
    approved: &Fingerprints,
) -> Vec<String> {
    let mut records = object(variables.get(OVERLAPS));
    let mut recorded: Vec<String> = records
        .remove(root)
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|path| path.as_str().map(str::to_owned))
        .collect();
    recorded.sort_unstable();
    recorded.dedup();
    let (cleared, kept): (Vec<_>, Vec<_>) = recorded
        .into_iter()
        .partition(|path| approved.contains_key(path));
    if !kept.is_empty() {
        records.insert(root.to_owned(), json!(kept));
    }
    let records = if records.is_empty() {
        Value::Null
    } else {
        Value::Object(records)
    };
    variables.insert(OVERLAPS.to_owned(), records);
    cleared
}

/// Retires the calls that ended sessions of this machine left in flight on an approved path.
/// A live owner's calls stay, and so does a call that began on clean paths.
async fn release_ended_owner_calls(
    pool: &Pool,
    machine_id: Uuid,
    root: &str,
    approved: &Fingerprints,
) -> Result<BTreeMap<Uuid, Vec<String>>, DomainError> {
    let touches = |entry: &Value| {
        entry.get("root").and_then(Value::as_str) == Some(root)
            && entry
                .get("dirty")
                .and_then(Value::as_object)
                .is_some_and(|dirty| dirty.keys().any(|path| approved.contains_key(path)))
    };
    let live = TERMINAL_OWNER_STATUSES.as_slice();
    let owners = pool
        .transaction(None, async |txn| -> Result<_, TransactionError> {
            txn.query(
                "SELECT v.session_id, v.variables -> $1::text
                 FROM session_variables v JOIN sessions s ON s.id = v.session_id
                 WHERE NOT (s.status = ANY($2)) AND s.machine_id = $3
                   AND jsonb_typeof(v.variables -> $1::text) = 'object'",
                &[&CALLS, &live, &machine_id],
            )
            .await
        })
        .await
        .map_err(DomainError::internal)?;
    let mut released = BTreeMap::new();
    for owner in owners {
        let calls: Value = owner.get(1);
        if !calls
            .as_object()
            .is_some_and(|calls| calls.values().any(touches))
        {
            continue;
        }
        let session_id: Uuid = owner.get(0);
        let retired = pool
            .transaction(None, async |txn| {
                mutate_in(txn, session_id, &[CALLS], false, |variables| {
                    let mut retired = Vec::new();
                    if let Some(Value::Object(calls)) = variables.get_mut(CALLS) {
                        calls.retain(|call, entry| {
                            let retire = touches(entry);
                            if retire {
                                retired.push(call.clone());
                            }
                            !retire
                        });
                    }
                    let changed = !retired.is_empty();
                    (retired, changed)
                })
                .await
            })
            .await
            .map_err(DomainError::internal)?;
        if !retired.is_empty() {
            released.insert(session_id, retired);
        }
    }
    Ok(released)
}

/// The resolved checkout root and each named path's fingerprint, or Python's refusal.
fn fingerprints(checkout_root: &str, paths: &[String]) -> Result<(String, Fingerprints), String> {
    let root = checkout(checkout_root).ok_or_else(|| {
        format!(
            "Checkout {} is not an absolute path.",
            string_repr(checkout_root)
        )
    })?;
    let mut fingerprints = Fingerprints::new();
    for path in paths {
        let relative = checkout_relative(&root, path)?;
        let digest = fingerprint(&Path::new(&root).join(&relative))
            .map_err(|error| format!("{path} is not a file: {error}"))?;
        fingerprints.insert(relative, digest);
    }
    if fingerprints.is_empty() {
        return Err("Name at least one path to approve.".to_owned());
    }
    Ok((root, fingerprints))
}

/// Python's `normalize_task_checkout_root`. Another user's `~name` is refused.
fn checkout(root: &str) -> Option<String> {
    let path = match root.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            std::env::home_dir()?.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(root),
    };
    if !path.is_absolute() {
        return None;
    }
    resolve_path(&path)?.to_str().map(str::to_owned)
}

/// The path below `root`. Its directory is resolved, so a link cannot lead outside, and its
/// last name is kept, so an approval can name a link itself.
fn checkout_relative(root: &str, path: &str) -> Result<String, String> {
    let mut joined = PathBuf::new();
    for component in Path::new(root).join(path).components() {
        if component == Component::ParentDir {
            joined.pop();
        } else {
            joined.push(component);
        }
    }
    let resolved = match (joined.parent(), joined.file_name()) {
        (Some(parent), Some(name)) => resolve_path(parent).map(|parent| parent.join(name)),
        _ => Some(joined),
    };
    let relative = resolved
        .as_deref()
        .and_then(|resolved| resolved.strip_prefix(root).ok())
        .and_then(|relative| {
            let names: Option<Vec<_>> = relative.iter().map(|name| name.to_str()).collect();
            Some(names?.join("/"))
        })
        .ok_or_else(|| format!("{} is outside checkout {root}.", string_repr(path)))?;
    if relative.is_empty() || py_strip(path).is_empty() {
        return Err(format!(
            "{} does not name a path inside checkout {root}.",
            string_repr(path)
        ));
    }
    Ok(relative)
}

/// Python's `file_fingerprint`: the git blob digest of a regular file's bytes or of a link's
/// target, and none for an absent path. Anything else is an error.
pub fn fingerprint(path: &Path) -> io::Result<Option<String>> {
    let content = match content(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        content => content?,
    };
    Ok(Some(git_blob_sha1(&content)))
}

/// Return the SHA-1 Git blob digest of complete file or link-target bytes.
pub fn git_blob_sha1(content: &[u8]) -> String {
    let mut digest = Sha1::new();
    digest.update(format!("blob {}\0", content.len()));
    digest.update(content);
    format!("{:x}", digest.finalize())
}

fn content(path: &Path) -> io::Result<Vec<u8>> {
    if path.symlink_metadata()?.is_symlink() {
        return Ok(path.read_link()?.into_os_string().into_encoded_bytes());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    // A link or pipe put here after the check above is refused, and never followed or waited on.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    let mut file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    Ok(content)
}
