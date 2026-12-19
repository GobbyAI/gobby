//! Delivers a failed compact handoff whose provider boundary landed late, ported from
//! Python's `sessions/handoff_reconciliation.py` and `sessions/transcript_cursor.py`.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::handoff_records::{FoundWork, HandoffError, insert_compact_receipt};
use crate::handoff_state::{
    Delivered, FAILED, GATE, NOT_DELIVERABLE, PENDING, arm_found_work_gate, has_open_work,
    lock_variables, names_attempt, release_gate, store_variables, text,
};
use crate::refs::python_uuid;
use crate::transcript_service::HubTranscripts;

const DELIVERY_FAILURES: &str = "context_compact_handoff_delivery_failures";
pub(crate) const NOTIFICATION: &str = "compact_notification_started_at";
pub(crate) const UNCONFIRMED: &str = "compact_unconfirmed";
/// How long after authoring a provider boundary can still deliver an unconfirmed compact.
pub(crate) const UNCONFIRMED_WINDOW: TimeDelta = TimeDelta::minutes(20);
const LATE_WINDOW: TimeDelta = TimeDelta::minutes(10);

/// Whether the gate is a failed Codex Enter write recorded before those had an error code.
pub(crate) fn is_legacy_enter_failure(gate: &Value, source: &str) -> bool {
    let Some((pane, action)) = text(Some(gate), "reason").and_then(|r| r.split_once(" (session "))
    else {
        return false;
    };
    source == "codex"
        && gate.get("error_code").is_none_or(Value::is_null)
        && gate.get("clear_session") == Some(&Value::Bool(false))
        && pane.contains(" key write failed (")
        && pane.ends_with(": enter")
        && action.ends_with(" while submitting /compact)")
}

/// Delivers the session's own failed attempt when a provider boundary confirms its compact
/// in time, and nothing newer was authored.
pub(crate) async fn reconcile_late_compact(
    pool: &Pool,
    session_id: Uuid,
    attempt_id: &str,
    transcripts: Option<&HubTranscripts>,
) -> Result<Option<Delivered>, HandoffError> {
    pool.transaction(None, async |tx| -> Result<_, HandoffError> {
        let session = tx
            .query_opt(
                "SELECT source, transcript_path, external_id FROM sessions
                 WHERE id = $1 AND status = 'active' FOR UPDATE",
                &[&session_id],
            )
            .await?;
        let Some(session) = session else {
            return Ok(None);
        };
        let source: String = session.get(0);
        let Some(mut variables) = lock_variables(tx, session_id).await? else {
            return Ok(None);
        };
        let (failed, gate) = (variables.get(FAILED), variables.get(GATE));
        let code = text(gate, "error_code");
        let legacy = gate.is_some_and(|gate| is_legacy_enter_failure(gate, &source));
        let flag = |name: &str| {
            gate.and_then(|gate| gate.get(name))
                .and_then(Value::as_bool)
        };
        if !names_attempt(failed, attempt_id)
            || text(failed, "delivery_state") != Some(NOT_DELIVERABLE)
            || !names_attempt(gate, attempt_id)
            || flag("delivery_failed") != Some(true)
            || flag("clear_session") != Some(false)
            || !(legacy
                || matches!(
                    code,
                    Some("interrupt_unconfirmed" | UNCONFIRMED | "compact_failed")
                ))
            || variables.contains_key(PENDING)
        {
            return Ok(None);
        }
        let Some(handoff_id) = text(failed, "handoff_record_id").and_then(python_uuid) else {
            return Ok(None);
        };
        let handoff = tx
            .query_opt(
                "SELECT h.rendered_markdown, h.authored_at FROM session_handoffs h
                 WHERE h.id = $1 AND h.session_id = $2
                   AND NOT EXISTS (SELECT 1 FROM session_handoff_deliveries d
                                   WHERE d.handoff_id = h.id)
                   AND NOT EXISTS (SELECT 1 FROM session_handoffs later
                                   WHERE later.session_id = h.session_id
                                     AND later.authored_at > h.authored_at)
                 FOR UPDATE OF h",
                &[&handoff_id, &session_id],
            )
            .await?;
        let Some(handoff) = handoff else {
            return Ok(None);
        };
        let authored: DateTime<Utc> = handoff.get(1);
        let window = if code == Some(UNCONFIRMED) {
            UNCONFIRMED_WINDOW
        } else {
            LATE_WINDOW
        };
        let deadline = authored + window;
        let transcript: Option<String> = session.get(1);
        let external_id = session.get(2);
        let notification = (!legacy).then(|| variables.get(NOTIFICATION)).flatten();
        let confirmed = has_compact_boundary(
            notification,
            &source,
            transcript,
            external_id,
            authored,
            deadline,
            transcripts,
        )
        .await;
        if !confirmed {
            return Ok(None);
        }
        insert_compact_receipt(tx, handoff_id, attempt_id, session_id).await?;
        let recorded = failed.and_then(|failed| failed.get("found_work"));
        let found_work = FoundWork::from_marker(recorded);
        let gate_armed = has_open_work(&found_work) || recorded.is_none();
        if gate_armed {
            arm_found_work_gate(&mut variables);
        }
        variables.remove(FAILED);
        release_gate(&mut variables, attempt_id);
        variables.insert(DELIVERY_FAILURES.to_owned(), json!(0));
        store_variables(tx, session_id, variables).await?;
        Ok(Some(Delivered {
            markdown: handoff.get(0),
            found_work,
            gate_armed,
        }))
    })
    .await
}

/// The same bounded provider evidence protects both late delivery and expiry.
pub(crate) async fn has_compact_boundary(
    notification: Option<&Value>,
    source: &str,
    transcript: Option<String>,
    external_id: String,
    since: DateTime<Utc>,
    deadline: DateTime<Utc>,
    _transcripts: Option<&HubTranscripts>,
) -> bool {
    if notification
        .and_then(Value::as_str)
        .is_some_and(|boundary| within(boundary, since, deadline))
    {
        return true;
    }
    let Some(path) = transcript.filter(|path| source == "codex" && !path.is_empty()) else {
        return false;
    };
    // A reader that panics has confirmed nothing.
    tokio::task::spawn_blocking(move || rollout_compacted(&path, &external_id, since, deadline))
        .await
        .unwrap_or(false)
}

/// Whether the text is a time with an offset between the two.
fn within(boundary: &str, authored: DateTime<Utc>, deadline: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(boundary)
        .is_ok_and(|boundary| authored <= boundary && boundary <= deadline)
}

/// Whether this session's own rollout file records a compact in the window.
fn rollout_compacted(
    path: &str,
    external_id: &str,
    authored: DateTime<Utc>,
    deadline: DateTime<Utc>,
) -> bool {
    let mut options = OpenOptions::new();
    options.read(true);
    // The session's rows are locked here, so a pipe at this path is never waited on.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let Ok(file) = options.open(expand_user(path)) else {
        return false;
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let mut lines = BufReader::new(file).split(b'\n').map_while(Result::ok);
    let owned = lines
        .next()
        .and_then(|line| serde_json::from_slice::<Value>(&line).ok())
        .is_some_and(|first| {
            first["type"] == "session_meta" && first["payload"]["id"] == external_id
        });
    owned
        && lines.any(|line| {
            line.windows(9).any(|part| part == b"compacted")
                && serde_json::from_slice::<Value>(&line).is_ok_and(|record| {
                    record["type"] == "compacted"
                        && record["timestamp"]
                            .as_str()
                            .is_some_and(|boundary| within(boundary, authored, deadline))
                })
        })
}

/// Python's `expanduser` for the daemon's own user.
fn expand_user(path: &str) -> PathBuf {
    match (path.strip_prefix('~'), std::env::home_dir()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => Path::new(path).to_path_buf(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_pipe_at_the_rollout_path_is_refused_without_waiting() {
        let path = std::env::temp_dir().join(format!("gobby-rollout-{}", Uuid::new_v4()));
        let made = Command::new("mkfifo").arg(&path).status().expect("mkfifo");
        assert!(made.success(), "mkfifo: {made}");
        let rollout = path.to_str().expect("UTF-8 path").to_owned();
        let (sender, answer) = mpsc::channel();
        std::thread::spawn(move || {
            let now = Utc::now();
            sender.send(rollout_compacted(&rollout, "thread", now, now))
        });
        let answered = answer.recv_timeout(Duration::from_secs(10));
        std::fs::remove_file(&path).expect("remove the pipe");
        assert_eq!(answered, Ok(false));
    }
}
