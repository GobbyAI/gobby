//! Transactional session expiry for verified reused terminal contexts.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Transaction;
use uuid::Uuid;

use crate::mutate::StatusSink;

pub const SCAN_LIMIT: u32 = 200;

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
    _tx: &Transaction<'_>,
    _scope: Scope,
    _limit: u32,
) -> Result<Vec<Candidate>, DomainError> {
    Ok(Vec::new())
}

/// `verify` supplies current runtime facts while the candidate row is locked.
pub async fn expire(
    _tx: &Transaction<'_>,
    _scope: Scope,
    _candidate: Candidate,
    _verify: impl AsyncFnOnce() -> Result<Option<VerifiedContext>, DomainError>,
    _sink: StatusSink,
) -> Result<bool, DomainError> {
    Ok(false)
}

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;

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
