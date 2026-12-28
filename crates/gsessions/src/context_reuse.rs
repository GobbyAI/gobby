//! Transactional session expiry for verified reused terminal contexts.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Transaction;
use gobby_core::session_variables::{SessionVariableMutation, mutate_in};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::mutate::{CONTESTED_TERMINAL_EXPIRY, StatusSink, update_status_in};

pub const SCAN_LIMIT: u32 = 200;

const ELIGIBLE: [&str; 4] = ["active", "paused", "waiting", "idle"];

#[derive(Clone, Copy)]
pub struct Scope {
    pub session: Uuid,
    pub project: Uuid,
    pub machine: Uuid,
}

#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    pub id: Uuid,
    pub updated_at: DateTime<Utc>,
}

pub struct VerifiedContext {
    pub terminal: Option<Uuid>,
    pub tty: Option<String>,
    pub pid: u32,
    pub started_at: f64,
}

pub async fn scan(
    tx: &Transaction<'_>,
    scope: Scope,
    limit: u32,
) -> Result<Vec<Candidate>, DomainError> {
    let rows = tx
        .query(
            "SELECT id, updated_at FROM sessions
         WHERE project_id = $1 AND machine_id = $2 AND id <> $3
           AND session_type = 'terminal' AND status = ANY($4)
           AND terminal_context IS NOT NULL
         ORDER BY updated_at DESC, id DESC LIMIT $5",
            &[
                &scope.project,
                &scope.machine,
                &scope.session,
                &&ELIGIBLE[..],
                &i64::from(limit.min(SCAN_LIMIT)),
            ],
        )
        .await
        .map_err(DomainError::internal)?;
    rows.into_iter()
        .map(|row| {
            Ok(Candidate {
                id: row.try_get(0).map_err(DomainError::internal)?,
                updated_at: row.try_get(1).map_err(DomainError::internal)?,
            })
        })
        .collect()
}

/// `verify` supplies current runtime facts while the candidate row is locked.
pub async fn expire(
    tx: &Transaction<'_>,
    scope: Scope,
    candidate: Candidate,
    verify: impl AsyncFnOnce() -> Result<Option<VerifiedContext>, DomainError>,
    sink: StatusSink,
) -> Result<bool, DomainError> {
    tx.acquire_lock(&SessionVariableMutation {
        session_id: candidate.id,
    })
    .await
    .map_err(DomainError::internal)?;
    let row = tx
        .query_opt(
            "SELECT stale.terminal_context FROM sessions stale
         WHERE stale.id = $1 AND stale.updated_at = $2
           AND stale.project_id = $3 AND stale.machine_id = $4 AND stale.id <> $5
           AND stale.session_type = 'terminal' AND stale.status = ANY($6)
           AND stale.terminal_context IS NOT NULL
           AND EXISTS (SELECT 1 FROM sessions caller WHERE caller.id = $5
                       AND caller.project_id = $3 AND caller.machine_id = $4
                       AND caller.session_type = 'terminal')
         FOR UPDATE OF stale",
            &[
                &candidate.id,
                &candidate.updated_at,
                &scope.project,
                &scope.machine,
                &scope.session,
                &&ELIGIBLE[..],
            ],
        )
        .await
        .map_err(DomainError::internal)?;
    let Some(row) = row else { return Ok(false) };
    let stored: Value = row.try_get(0).map_err(DomainError::internal)?;
    let Some(stored) = crate::model::terminal_context(Some(&stored)) else {
        return Ok(false);
    };
    let Some(current) = verify().await? else {
        return Ok(false);
    };
    if !reused(&current, &stored) {
        return Ok(false);
    }
    if update_status_in(tx, candidate.id, "expired", None, sink)
        .await?
        .is_none()
    {
        return Ok(false);
    }
    let marker = json!({
        "cause": "context_reuse",
        "created_at": Utc::now().format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string(),
    });
    mutate_in(
        tx,
        candidate.id,
        &[CONTESTED_TERMINAL_EXPIRY],
        false,
        |variables| {
            variables.insert(CONTESTED_TERMINAL_EXPIRY.to_owned(), marker);
            ((), true)
        },
    )
    .await
    .map_err(DomainError::internal)?;
    Ok(true)
}

fn reused(current: &VerifiedContext, stored: &Value) -> bool {
    let terminal = stored
        .get("gobby_terminal_id")
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok());
    let tty = stored.get("tty").and_then(Value::as_str);
    current
        .terminal
        .is_some_and(|value| Some(value) == terminal)
        || current
            .tty
            .as_deref()
            .is_some_and(|value| Some(value) == tty)
        || (stored.get("parent_pid").and_then(Value::as_u64) == Some(u64::from(current.pid))
            && stored.get("parent_create_time").and_then(Value::as_f64) == Some(current.started_at))
}

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
pub(crate) mod support;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gobby_core::postgres_pool::Pool;
    use serde_json::{Value, json};

    use super::support::{MACHINE, MARKER, PROJECT, SESSION, USER, with_session};
    use super::*;

    const CURRENT: Uuid = Uuid::from_u128(0x3200000000004000800000000000000a);
    const TERMINAL: Uuid = Uuid::from_u128(0x3200000000004000800000000000000b);
    const SCOPE: Scope = Scope {
        session: CURRENT,
        project: PROJECT,
        machine: MACHINE,
    };
    const TTY: &str = "/dev/ttys002";
    const PID: u32 = 73;
    const BIRTH: f64 = 1_700_000_000.25;

    fn verified(terminal: Option<Uuid>, tty: Option<&str>) -> VerifiedContext {
        VerifiedContext {
            terminal,
            tty: tty.map(str::to_owned),
            pid: PID,
            started_at: BIRTH,
        }
    }

    #[test]
    fn terminal_id_match_writes_context_reuse_marker() -> anyhow::Result<()> {
        let (expired, status, variables) =
            run_expiry(json!({"gobby_terminal_id": TERMINAL}), Some(TERMINAL), None)?;
        assert!(expired);
        assert_eq!(status, "expired");
        assert_eq!(variables[MARKER]["cause"], "context_reuse");
        assert_eq!(variables["keep"], true);
        Ok(())
    }

    #[test]
    fn os_tty_match_requires_no_terminal_id_or_matching_process() -> anyhow::Result<()> {
        let (expired, status, _) =
            run_expiry(json!({"tty": TTY, "parent_pid": 12}), None, Some(TTY))?;
        assert!(expired);
        assert_eq!(status, "expired");
        Ok(())
    }

    #[test]
    fn verified_process_match_requires_no_terminal_id_or_tty() -> anyhow::Result<()> {
        let (expired, status, _) = run_expiry(
            json!({"parent_pid": PID, "parent_create_time": BIRTH}),
            None,
            None,
        )?;
        assert!(expired);
        assert_eq!(status, "expired");
        Ok(())
    }

    #[test]
    fn different_tty_and_process_are_left_alone() -> anyhow::Result<()> {
        let (expired, status, variables) = run_expiry(
            json!({"tty": "/dev/ttys055", "parent_pid": PID, "parent_create_time": BIRTH + 2.0}),
            None,
            Some(TTY),
        )?;
        assert!(!expired);
        assert_eq!(status, "active");
        assert_eq!(variables[MARKER]["cause"], "terminal_drain");
        Ok(())
    }

    #[test]
    fn scan_caps_results_and_excludes_other_scopes_and_statuses() -> anyhow::Result<()> {
        with_session("active", async |pool| {
            pool.transaction(None, async |tx| {
                let other_project = Uuid::new_v4();
                let other_machine = Uuid::new_v4();
                tx.execute("INSERT INTO projects (id, name) VALUES ($1, 'other project')", &[&other_project]).await?;
                tx.execute("INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1, 'other machine', $2)", &[&other_machine, &USER]).await?;
                tx.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, updated_at, terminal_context)
                     SELECT gen_random_uuid(), 'eligible-' || i, $1, 'codex', $2, 100 + i,
                       (ARRAY['active','paused','waiting','idle'])[1 + i % 4],
                       now() + make_interval(secs => i), '{}'::jsonb
                     FROM generate_series(1, 201) AS i",
                    &[&MACHINE, &PROJECT],
                ).await?;
                tx.execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, updated_at, terminal_context)
                     VALUES ($1, 'current', $2, 'codex', $3, 399, 'active', now() + interval '1 hour', '{}'::jsonb),
                            (gen_random_uuid(), 'foreign-project', $2, 'codex', $4, 400, 'active', now() + interval '1 hour', '{}'::jsonb),
                            (gen_random_uuid(), 'foreign-machine', $5, 'codex', $3, 401, 'active', now() + interval '1 hour', '{}'::jsonb),
                            (gen_random_uuid(), 'completed', $2, 'codex', $3, 402, 'completed', now() + interval '1 hour', '{}'::jsonb)",
                    &[&CURRENT, &MACHINE, &PROJECT, &other_project, &other_machine],
                ).await?;
                let candidates = scan(tx, SCOPE, SCAN_LIMIT + 20).await?;
                let expected = tx.query("SELECT id FROM sessions WHERE external_id LIKE 'eligible-%' ORDER BY updated_at DESC LIMIT 200", &[]).await?;
                assert_eq!(candidates.iter().map(|row| row.id).collect::<Vec<_>>(), expected.iter().map(|row| row.get::<_, Uuid>(0)).collect::<Vec<_>>());
                Ok::<_, anyhow::Error>(())
            }).await
        })
    }

    #[test]
    fn changed_row_or_lost_proof_after_scan_refuses_expiry() -> anyhow::Result<()> {
        with_session("active", async |pool| {
            seed_caller(&pool).await?;
            let candidate = pool
                .transaction(None, async |tx| {
                    tx.execute(
                        "UPDATE sessions SET terminal_context = $2 WHERE id = $1",
                        &[&SESSION, &json!({"tty": TTY})],
                    )
                    .await?;
                    let rows = scan(tx, SCOPE, SCAN_LIMIT).await?;
                    let [candidate] = rows.as_slice() else {
                        panic!("expected one candidate, found {rows:?}")
                    };
                    Ok::<_, anyhow::Error>(*candidate)
                })
                .await?;
            pool.transaction(None, async |tx| {
                assert!(!expire(tx, SCOPE, candidate, async || Ok(None), Arc::new(|_| {})).await?);
                let other_scope = Scope {
                    machine: Uuid::new_v4(),
                    ..SCOPE
                };
                assert!(
                    !expire(
                        tx,
                        other_scope,
                        candidate,
                        async || Ok(Some(verified(None, Some(TTY)))),
                        Arc::new(|_| {})
                    )
                    .await?
                );
                Ok::<_, anyhow::Error>(())
            })
            .await?;
            pool.transaction(None, async |tx| {
                tx.execute("UPDATE sessions SET terminal_context = $2, updated_at = updated_at + interval '1 second' WHERE id = $1", &[&SESSION, &json!({"tty": TTY,"parent_pid": 72})]).await?;
                assert!(!expire(tx, SCOPE, candidate, async || Ok(Some(verified(None, Some(TTY)))), Arc::new(|_| {})).await?);
                let status: String = tx.query_one("SELECT status FROM sessions WHERE id = $1", &[&SESSION]).await?.get(0);
                assert_eq!(status, "active");
                Ok::<_, anyhow::Error>(())
            }).await
        })
    }

    async fn seed_caller(pool: &Pool) -> anyhow::Result<()> {
        pool.transaction(None, async |tx| {
            tx.execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
                 VALUES ($1, 'current', $2, 'codex', $3, 400, 'active')",
                &[&CURRENT, &MACHINE, &PROJECT],
            ).await?;
            Ok(())
        }).await
    }

    fn run_expiry(
        stored: Value,
        terminal: Option<Uuid>,
        tty: Option<&str>,
    ) -> anyhow::Result<(bool, String, Value)> {
        with_session("active", async move |pool| {
            seed_caller(&pool).await?;
            let candidate = pool
                .transaction(None, async |tx| {
                    let row = tx.query_one(
                    "UPDATE sessions SET terminal_context = $2 WHERE id = $1 RETURNING updated_at",
                    &[&SESSION, &stored],
                )
                .await?;
                    Ok::<_, anyhow::Error>(Candidate {
                        id: SESSION,
                        updated_at: row.get(0),
                    })
                })
                .await?;
            let expired = pool
                .transaction(None, async |tx| {
                    let expired = expire(
                        tx,
                        SCOPE,
                        candidate,
                        async || Ok(Some(verified(terminal, tty))),
                        Arc::new(|_| {}),
                    )
                    .await?;
                    Ok::<_, anyhow::Error>(expired)
                })
                .await?;
            let (status, variables) = pool.transaction(None, async |tx| {
                let row = tx.query_one("SELECT s.status, v.variables FROM sessions s JOIN session_variables v ON v.session_id = s.id WHERE s.id = $1", &[&SESSION]).await?;
                Ok::<_, anyhow::Error>((row.get::<_, String>(0), row.get::<_, Value>(1)))
            }).await?;
            Ok((expired, status, variables))
        })
    }
}
