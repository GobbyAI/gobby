//! External write grant checks for native spawn.

use std::{collections::BTreeSet, future::Future, path::Path};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

pub const EXTERNAL_WRITE_GRANT: &str = "external_write_grant";

/// Spawn options and the machine receiving the launch.
pub struct WriteGrantRequest<'a> {
    pub paths: &'a [String],
    pub reason: Option<&'a str>,
    pub local_machine_id: Uuid,
    pub launch_machine_id: Uuid,
    pub asserted_at: DateTime<Utc>,
}

/// Session and run facts read by the spawn caller from the authoritative stores.
pub struct WriteGrantSession<'a> {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub parent_session_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub run: Option<WriteGrantRun<'a>>,
}

/// The explicit session run or the run found by child session.
pub struct WriteGrantRun<'a> {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub child_session_id: Option<Uuid>,
    pub resume_metadata: Option<&'a Value>,
}

/// Authorizes a launch grant without mutating the session, run, or filesystem.
/// The local validator resolves and checks each requested root in input order.
pub async fn resolve_write_grant<Fut>(
    request: WriteGrantRequest<'_>,
    session: Option<&WriteGrantSession<'_>>,
    mut canonicalize: impl FnMut(Vec<String>) -> Fut,
) -> Result<Option<Value>, String>
where
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    if request.paths.is_empty() {
        return Ok(None);
    }
    let reason = grant_reason(request.reason)?;
    validate_absolute_paths(request.paths)?;
    let remote = request.launch_machine_id != request.local_machine_id;
    let session = session.ok_or("External write grants require a recorded asserting session")?;
    let managed = session.parent_session_id.is_some() || session.agent_run_id.is_some();
    let granting_run = if remote {
        if managed || session.run.is_some() {
            return Err(format!(
                "A managed write grant applies only on its run's machine, so it cannot authorize a run on {}",
                request.launch_machine_id
            ));
        }
        None
    } else {
        if session.machine_id != request.launch_machine_id {
            return Err(
                "External write grants apply only on the asserting session's machine".into(),
            );
        }
        match &session.run {
            Some(run) => {
                if run.child_session_id != Some(session.id)
                    || session.agent_run_id.is_some_and(|id| id != run.id)
                {
                    return Err(
                        "External write grant session/run relationship is inconsistent".into(),
                    );
                }
                if run.machine_id != request.launch_machine_id {
                    return Err(
                        "Managed external write grants apply only on the granting run's machine"
                            .into(),
                    );
                }
                Some(run)
            }
            None if managed => {
                return Err(
                    "Managed session has no recorded run for external write delegation".into(),
                );
            }
            None => None,
        }
    };
    let precision = if request.asserted_at.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    let mut audit = json!({
        "requested_roots": request.paths,
        "reason": reason,
        "asserting_session_id": session.id,
        "parent_run_id": granting_run.map(|run| run.id),
        "asserted_at": request.asserted_at.to_rfc3339_opts(precision, false),
    });
    if remote {
        audit["machine_id"] = json!(request.launch_machine_id);
    } else {
        let allowed = match granting_run {
            Some(run) => {
                let allowed = revalidate_roots(run.resume_metadata, &mut canonicalize).await?;
                if allowed.is_empty() {
                    return Err("Managed children may only delegate recorded external roots or subdirectories".into());
                }
                Some(allowed)
            }
            None => None,
        };
        let roots = checked_roots(request.paths, &mut canonicalize).await?;
        if allowed.is_some_and(|allowed| {
            roots
                .iter()
                .any(|root| !allowed.iter().any(|base| Path::new(root).starts_with(base)))
        }) {
            return Err(
                "Managed children may only delegate recorded external roots or subdirectories"
                    .into(),
            );
        }
        audit["canonical_roots"] = json!(roots);
    }
    Ok(Some(audit))
}

fn grant_reason(reason: Option<&str>) -> Result<&str, String> {
    reason
        .map(|value| {
            value.trim_matches(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
        })
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Nonempty extra_write_paths require a nonblank write_paths_reason".into())
}

fn validate_absolute_paths(paths: &[String]) -> Result<(), String> {
    if let Some(path) = paths.iter().find(|path| !Path::new(path).is_absolute()) {
        return Err(format!("External write root must be absolute: {path:?}"));
    }
    Ok(())
}

async fn checked_roots<Fut>(
    paths: &[String],
    canonicalize: &mut impl FnMut(Vec<String>) -> Fut,
) -> Result<Vec<String>, String>
where
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut canonical = canonicalize(paths.to_vec()).await?;
    if canonical.len() != paths.len() || canonical.iter().any(|path| !Path::new(path).is_absolute())
    {
        return Err("External write root validation returned incomplete canonical roots".into());
    }
    let mut seen = BTreeSet::new();
    canonical.retain(|path| seen.insert(path.clone()));
    Ok(canonical)
}

/// Check the grant a run's metadata records against the filesystem of today. Returns its roots.
pub async fn revalidate_write_grant<Fut>(
    metadata: &Value,
    mut canonicalize: impl FnMut(Vec<String>) -> Fut,
) -> Result<Vec<String>, String>
where
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    revalidate_roots(Some(metadata), &mut canonicalize).await
}

async fn revalidate_roots<Fut>(
    metadata: Option<&Value>,
    canonicalize: &mut impl FnMut(Vec<String>) -> Fut,
) -> Result<Vec<String>, String>
where
    Fut: Future<Output = Result<Vec<String>, String>>,
{
    let invalid = || "Invalid external write grant metadata".to_owned();
    let Some(metadata) = metadata.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(grant) = metadata
        .as_object()
        .ok_or_else(invalid)?
        .get(EXTERNAL_WRITE_GRANT)
    else {
        return Ok(Vec::new());
    };
    if grant.is_null() {
        return Ok(Vec::new());
    }
    let requested: Vec<String> =
        serde_json::from_value(grant.get("requested_roots").ok_or_else(invalid)?.clone())
            .map_err(|_| invalid())?;
    if !requested.is_empty() {
        grant_reason(grant.get("reason").and_then(Value::as_str))?;
        validate_absolute_paths(&requested)?;
    }
    let checked = checked_roots(&requested, canonicalize).await?;
    if grant.get("canonical_roots") != Some(&json!(checked)) {
        return Err("External write grant canonical identity changed".into());
    }
    Ok(checked)
}
