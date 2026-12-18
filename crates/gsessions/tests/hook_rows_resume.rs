mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_sessions::events::StatusEffects;
use gobby_sessions::hook_rows::resume::{HookResumeRebind, ResumeOwner};
use gobby_sessions::hook_rows::{
    HookExternalSession, HookLaunchBinding, HookLaunchRotation, HookLaunchRowKind,
    HookMutationScope, HookRows,
};
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::{SessionLock, StatusSink};
use serde_json::{Map, Value, json};
use support::{MACHINE, PROJECT, SESSION, with_session};
use tokio::sync::oneshot;
use uuid::Uuid;

const EXTERNAL: &str = "fixture-session";
const SOURCE: &str = "codex";
/// The owner the resume proof saw on the fixture row.
const OWNER: ResumeOwner = ResumeOwner {
    parent_pid: 4300,
    parent_create_time: Some(1_700_000_000.5),
};
const OWNED: &str = r#"UPDATE sessions
    SET terminal_context = '{"parent_pid": 4300, "parent_create_time": 1700000000.5}'
    WHERE id = $1"#;

/// The fixture session, stored with the owner the resume proof saw.
fn with_owned<T>(status: &str, test: impl AsyncFnOnce(Pool) -> Result<T>) -> Result<T> {
    with_session(status, async |pool| {
        execute(&pool, OWNED).await?;
        test(pool).await
    })
}

fn collect_effects() -> (StatusSink, Arc<Mutex<Vec<StatusEffects>>>) {
    let effects = Arc::new(Mutex::new(Vec::new()));
    let sink = {
        let effects = effects.clone();
        Arc::new(move |effect| effects.lock().expect("resume effects").push(effect))
    };
    (sink, effects)
}

async fn add_project(pool: &Pool) -> Result<Uuid> {
    let project_id = Uuid::new_v4();
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        // Active project names are unique, and some tests add two projects.
        tx.execute(
            "INSERT INTO projects (id, name) VALUES ($1, $2)",
            &[&project_id, &format!("resume-target-{project_id}")],
        )
        .await?;
        Ok(())
    })
    .await?;
    Ok(project_id)
}

async fn execute(pool: &Pool, sql: &str) -> Result<()> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        tx.execute(sql, &[&SESSION]).await?;
        Ok(())
    })
    .await?;
    Ok(())
}

fn context() -> Map<String, Value> {
    json!({
        "parent_pid": 4300,
        "parent_create_time": 1_700_000_000.5,
        "tty": "/dev/fixture",
        "gone": null
    })
    .as_object()
    .expect("context object")
    .clone()
}

fn resume<'a>(
    target_project_id: Uuid,
    context: Option<&'a Map<String, Value>>,
) -> HookResumeRebind<'a> {
    HookResumeRebind {
        session_id: SESSION,
        observed_owner: OWNER,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
        target_project_id,
        source: SOURCE,
        observed_external_id: EXTERNAL,
        transcript_path: Some("/fixture/resumed.jsonl"),
        terminal_context: context,
        workflow_name: Some("fixture-flow"),
        agent_depth: 2,
        sandbox_enabled: Some(true),
    }
}

fn terminal_mapping(project_id: Uuid) -> HookExternalSession<'static> {
    HookExternalSession {
        external_id: EXTERNAL,
        source: SOURCE,
        project_id: Some(project_id),
        session_type: Some("terminal"),
    }
}

/// Every column the rebind may write, plus its write clock.
type Snapshot = (
    Uuid,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<Value>,
    Option<String>,
    Option<i32>,
    Option<bool>,
    Option<bool>,
    chrono::DateTime<chrono::Utc>,
);

fn snapshot(row: &SessionRow) -> Snapshot {
    (
        row.project_id,
        row.status.clone(),
        row.external_id.clone(),
        row.source.clone(),
        row.transcript_path.clone(),
        row.terminal_context.clone(),
        row.workflow_name.clone(),
        row.agent_depth,
        row.sandbox_enabled,
        row.transcript_processed,
        row.updated_at,
    )
}

async fn stored(rows: &HookRows<'_>) -> Result<SessionRow> {
    Ok(rows.get(SESSION).await?.expect("fixture row"))
}

/// A refused resume returns no row, writes nothing, emits nothing and caches nothing.
async fn assert_refused(pool: &Pool, target: Uuid, request: HookResumeRebind<'_>) -> Result<()> {
    let (sink, effects) = collect_effects();
    let rows = HookRows::new(pool, &sink, None, MACHINE);
    let before = snapshot(&stored(&rows).await?);

    assert!(rows.rebind_resumed_terminal(request).await?.is_none());

    assert_eq!(snapshot(&stored(&rows).await?), before);
    assert!(effects.lock().expect("resume effects").is_empty());
    assert!(
        rows.cached_session_row(terminal_mapping(target))
            .await?
            .is_none()
    );
    Ok(())
}

#[test]
fn an_eligible_resume_rebinds_the_runtime_and_moves_the_project() -> Result<()> {
    with_owned("active", async |pool| {
        let target = add_project(&pool).await?;
        let (sink, effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        execute(
            &pool,
            "UPDATE sessions SET transcript_processed = TRUE, agent_depth = 0 WHERE id = $1",
        )
        .await?;
        assert!(
            rows.cached_session_row(terminal_mapping(target))
                .await?
                .is_none()
        );
        let context = context();

        let row = rows
            .rebind_resumed_terminal(resume(target, Some(&context)))
            .await?
            .expect("eligible resume");

        assert_eq!(row.id, SESSION);
        assert_eq!(row.project_id, target);
        assert_eq!(row.external_id, EXTERNAL);
        assert_eq!(row.source, SOURCE);
        assert_eq!(row.session_type, "terminal");
        assert_eq!(row.status.as_deref(), Some("active"));
        assert_eq!(
            row.transcript_path.as_deref(),
            Some("/fixture/resumed.jsonl")
        );
        assert_eq!(
            row.terminal_context,
            Some(json!({
                "parent_pid": 4300,
                "parent_create_time": 1_700_000_000.5,
                "tty": "/dev/fixture"
            }))
        );
        assert_eq!(row.workflow_name.as_deref(), Some("fixture-flow"));
        assert_eq!(row.agent_depth, Some(2));
        assert_eq!(row.sandbox_enabled, Some(true));
        assert_eq!(row.transcript_processed, Some(false));
        assert_eq!(snapshot(&stored(&rows).await?), snapshot(&row));
        {
            let mut effects = effects.lock().expect("resume effects");
            assert_eq!(effects.len(), 1);
            let effect = effects.pop().expect("session update effect");
            assert_eq!(effect.session_id, SESSION);
            assert_eq!(effect.project_id, target);
            assert_eq!(effect.event, "session_updated");
            assert!(effect.transition.is_none());
        }
        assert_eq!(
            rows.cached_session_row(terminal_mapping(target))
                .await?
                .map(|row| row.id),
            Some(SESSION)
        );

        // A second resume in place keeps the workflow and sandbox it does not name, and
        // records the absent transcript and context as Python does.
        let again = rows
            .rebind_resumed_terminal(HookResumeRebind {
                scope: HookMutationScope {
                    machine_id: MACHINE,
                    project_id: target,
                },
                transcript_path: None,
                terminal_context: None,
                workflow_name: None,
                agent_depth: 0,
                sandbox_enabled: None,
                ..resume(target, None)
            })
            .await?
            .expect("resume in place");
        assert_eq!(again.project_id, target);
        assert_eq!(again.transcript_path, None);
        assert_eq!(again.terminal_context, Some(json!({})));
        assert_eq!(again.workflow_name.as_deref(), Some("fixture-flow"));
        assert_eq!(again.agent_depth, Some(0));
        assert_eq!(again.sandbox_enabled, Some(true));
        Ok(())
    })
}

#[test]
fn a_project_move_replaces_the_old_projects_mapping() -> Result<()> {
    with_owned("active", async |pool| {
        let target = add_project(&pool).await?;
        let (sink, _effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        assert_eq!(
            rows.lookup_session_id(terminal_mapping(PROJECT)).await?,
            Some(SESSION)
        );
        let context = context();

        rows.rebind_resumed_terminal(resume(target, Some(&context)))
            .await?
            .expect("eligible resume");

        assert!(
            rows.cached_session_row(terminal_mapping(PROJECT))
                .await?
                .is_none()
        );
        assert_eq!(
            rows.cached_session_row(terminal_mapping(target))
                .await?
                .map(|row| row.id),
            Some(SESSION)
        );
        Ok(())
    })
}

#[test]
fn a_resume_from_another_machine_is_refused() -> Result<()> {
    with_owned("active", async |pool| {
        let target = add_project(&pool).await?;
        let context = context();
        let request = HookResumeRebind {
            scope: HookMutationScope {
                machine_id: Uuid::new_v4(),
                project_id: PROJECT,
            },
            ..resume(target, Some(&context))
        };
        assert_refused(&pool, target, request).await
    })
}

#[test]
fn a_resume_from_another_source_is_refused() -> Result<()> {
    with_owned("active", async |pool| {
        let target = add_project(&pool).await?;
        let context = context();
        let request = HookResumeRebind {
            source: "claude",
            ..resume(target, Some(&context))
        };
        assert_refused(&pool, target, request).await
    })
}

#[test]
fn a_resume_scoped_to_another_current_project_is_refused() -> Result<()> {
    with_owned("active", async |pool| {
        let target = add_project(&pool).await?;
        let context = context();
        let request = HookResumeRebind {
            scope: HookMutationScope {
                machine_id: MACHINE,
                project_id: target,
            },
            ..resume(target, Some(&context))
        };
        assert_refused(&pool, target, request).await
    })
}

#[test]
fn a_web_chat_row_is_not_resumed_as_a_terminal() -> Result<()> {
    with_owned("active", async |pool| {
        let target = add_project(&pool).await?;
        execute(
            &pool,
            "UPDATE sessions SET session_type = 'web_chat' WHERE id = $1",
        )
        .await?;
        let context = context();
        assert_refused(&pool, target, resume(target, Some(&context))).await
    })
}

#[test]
fn a_deleted_row_is_not_resumed() -> Result<()> {
    with_owned("deleted", async |pool| {
        let target = add_project(&pool).await?;
        let context = context();
        assert_refused(&pool, target, resume(target, Some(&context))).await
    })
}

#[test]
fn an_unverified_candidate_external_id_is_refused() -> Result<()> {
    with_owned("active", async |pool| {
        let target = add_project(&pool).await?;
        let context = context();
        let request = HookResumeRebind {
            observed_external_id: "fixture-other-thread",
            ..resume(target, Some(&context))
        };
        assert_refused(&pool, target, request).await
    })
}

#[test]
fn a_paused_or_expired_row_resumes_to_active() -> Result<()> {
    for status in ["paused", "expired"] {
        with_owned(status, async |pool| {
            let target = add_project(&pool).await?;
            let (sink, effects) = collect_effects();
            let rows = HookRows::new(&pool, &sink, None, MACHINE);
            let context = context();

            let row = rows
                .rebind_resumed_terminal(resume(target, Some(&context)))
                .await?
                .unwrap_or_else(|| panic!("{status} row resumes"));

            assert_eq!(row.status.as_deref(), Some("active"), "{status}");
            assert_eq!(row.project_id, target, "{status}");
            let effect = {
                let mut effects = effects.lock().expect("resume effects");
                assert_eq!(effects.len(), 1, "{status}");
                effects.pop().expect("session update effect")
            };
            assert_eq!(effect.event, "session_updated", "{status}");
            let transition = effect.transition.expect("status transition");
            assert_eq!(transition.session_id, SESSION, "{status}");
            assert_eq!(transition.project_id, target, "{status}");
            assert_eq!(transition.status, "active", "{status}");
            assert_eq!(
                rows.cached_session_row(terminal_mapping(target))
                    .await?
                    .map(|row| row.id),
                Some(SESSION),
                "{status}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn a_rebound_external_id_under_the_lock_leaves_row_and_cache_untouched() -> Result<()> {
    with_owned("active", async |pool| {
        let target = add_project(&pool).await?;
        let (sink, effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);
        // The caller resolved and cached the row before another binding replaced its
        // external ID.
        assert_eq!(
            rows.lookup_session_id(terminal_mapping(PROJECT)).await?,
            Some(SESSION)
        );
        execute(
            &pool,
            "UPDATE sessions SET external_id = 'fixture-rebound' WHERE id = $1",
        )
        .await?;
        let before = snapshot(&stored(&rows).await?);
        let context = context();

        assert!(
            rows.rebind_resumed_terminal(resume(target, Some(&context)))
                .await?
                .is_none()
        );

        assert_eq!(snapshot(&stored(&rows).await?), before);
        assert_eq!(stored(&rows).await?.external_id, "fixture-rebound");
        assert!(effects.lock().expect("resume effects").is_empty());
        assert!(
            rows.cached_session_row(terminal_mapping(target))
                .await?
                .is_none()
        );
        Ok(())
    })
}

/// A terminal row for this machine and source, created after the fixture row.
async fn insert_newer(pool: &Pool, id: Uuid, external_id: &str, project_id: Uuid) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO sessions
                 (id, external_id, machine_id, source, project_id, seq_num, status, created_at)
             VALUES ($1, $2, $3, $4, $5, 1, 'active', now() + INTERVAL '1 hour')",
            &[&id, &external_id, &MACHINE, &SOURCE, &project_id],
        )
        .await?;
    Ok(())
}

#[test]
fn a_newer_row_for_the_thread_after_the_proof_leaves_row_and_cache_untouched() -> Result<()> {
    with_owned("expired", async |pool| {
        let target = add_project(&pool).await?;
        // After the proof chose the fixture row, a newer row for the same thread was
        // registered in a third project, so no unique index stops the rebind's write.
        let elsewhere = add_project(&pool).await?;
        insert_newer(&pool, Uuid::new_v4(), EXTERNAL, elsewhere).await?;
        let context = context();
        assert_refused(&pool, target, resume(target, Some(&context))).await
    })
}

/// Holds the thread's registration lock while `change` runs, proves from `pg_locks` that
/// `change` waits on an advisory lock, then releases it and returns what `change` did.
async fn change_waits_for_the_thread_lock(
    pool: &Pool,
    change: impl AsyncFnOnce() -> Result<bool, DomainError>,
) -> Result<bool> {
    let (held, acquired) = oneshot::channel();
    let holder = pool.transaction(None, async |tx| -> Result<bool, TransactionError> {
        tx.acquire_lock(&SessionLock::Registration {
            external_id: EXTERNAL,
            source: SOURCE,
            session_type: "terminal",
        })
        .await?;
        let _ = held.send(());
        // pg_locks is read live on every statement, so each poll's round trip paces the
        // loop and lets `change` run. The deadline is a failsafe only.
        let failsafe = Instant::now() + Duration::from_secs(30);
        while Instant::now() < failsafe {
            let waiting: i64 = tx
                .query_one(
                    "SELECT count(*) FROM pg_locks
                     WHERE locktype = 'advisory' AND NOT granted
                       AND pid <> pg_backend_pid()
                       AND database = (SELECT oid FROM pg_database
                                       WHERE datname = current_database())",
                    &[],
                )
                .await?
                .try_get(0)?;
            if waiting > 0 {
                return Ok(true);
            }
        }
        Ok(false)
    });
    let changed = async {
        acquired.await.expect("lock holder started");
        change().await
    };
    let (blocked, changed) = tokio::join!(holder, changed);
    assert!(
        blocked?,
        "the change did not wait on the thread's registration lock"
    );
    Ok(changed?)
}

#[test]
fn a_bind_onto_the_thread_waits_for_its_lock_and_then_stops_the_rebind() -> Result<()> {
    with_owned("expired", async |pool| {
        let target = add_project(&pool).await?;
        let elsewhere = add_project(&pool).await?;
        // A newer launch placeholder in a third project: unbound, its external ID is its
        // own ID until the launched CLI reports one.
        let placeholder = Uuid::new_v4();
        let unbound = placeholder.to_string();
        insert_newer(&pool, placeholder, &unbound, elsewhere).await?;
        let (sink, _effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);

        let bound = change_waits_for_the_thread_lock(&pool, async || {
            rows.bind_launch(HookLaunchBinding {
                session_id: placeholder,
                scope: HookMutationScope {
                    machine_id: MACHINE,
                    project_id: elsewhere,
                },
                source: SOURCE,
                kind: HookLaunchRowKind::Terminal,
                expected_external_id: &unbound,
                observed_external_id: EXTERNAL,
            })
            .await
        })
        .await?;

        assert!(bound);
        let placeholder_row = rows.get(placeholder).await?.expect("placeholder row");
        assert_eq!(placeholder_row.external_id, EXTERNAL);
        // The bound placeholder is now the thread's newest row, so the older row's
        // resume is refused.
        let context = context();
        assert_refused(&pool, target, resume(target, Some(&context))).await
    })
}

#[test]
fn a_rotation_onto_the_thread_waits_for_its_lock_and_then_stops_the_rebind() -> Result<()> {
    with_owned("expired", async |pool| {
        let target = add_project(&pool).await?;
        let elsewhere = add_project(&pool).await?;
        let compacted = Uuid::new_v4();
        insert_newer(&pool, compacted, "fixture-previous", elsewhere).await?;
        let (sink, _effects) = collect_effects();
        let rows = HookRows::new(&pool, &sink, None, MACHINE);

        let rotated = change_waits_for_the_thread_lock(&pool, async || {
            rows.rotate_launch(HookLaunchRotation {
                session_id: compacted,
                scope: HookMutationScope {
                    machine_id: MACHINE,
                    project_id: elsewhere,
                },
                source: SOURCE,
                kind: HookLaunchRowKind::Terminal,
                previous_external_id: "fixture-previous",
                observed_external_id: EXTERNAL,
            })
            .await
        })
        .await?;

        assert!(rotated);
        let compacted_row = rows.get(compacted).await?.expect("compacted row");
        assert_eq!(compacted_row.external_id, EXTERNAL);
        let context = context();
        assert_refused(&pool, target, resume(target, Some(&context))).await
    })
}

#[test]
fn an_owner_changed_after_the_proof_leaves_row_and_cache_untouched() -> Result<()> {
    // After the proof saw OWNER, another CLI took the row, the owner restarted, or the
    // owner was cleared.
    for changed in [
        r#"{"parent_pid": 4301, "parent_create_time": 1700000000.5}"#,
        r#"{"parent_pid": 4300, "parent_create_time": 1700000009.5}"#,
        r#"{"tty": "/dev/fixture"}"#,
    ] {
        with_owned("expired", async |pool| {
            let target = add_project(&pool).await?;
            pool.get()
                .await?
                .execute(
                    "UPDATE sessions SET terminal_context = $2::text::jsonb WHERE id = $1",
                    &[&SESSION, &changed],
                )
                .await?;
            let context = context();
            assert_refused(&pool, target, resume(target, Some(&context))).await
        })?;
    }
    Ok(())
}
