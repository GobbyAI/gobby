use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::lineage::{is_ancestor, nearest_live_parent_ids};
use gobby_sessions::lookup::{LookupError, find_by_terminal_context, find_current};
use gobby_sessions::refs::{SessionReference, resolve_session_ref};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use uuid::Uuid;

const PROJECT: &str = "10000000-0000-0000-0000-000000000001";
const OTHER_PROJECT: &str = "10000000-0000-0000-0000-000000000002";
const FIRST: &str = "a2000000-0000-0000-0000-000000000001";
const CHILD: &str = "a2000000-0000-0000-0000-000000000002";
const GRANDCHILD: &str = "a2000000-0000-0000-0000-000000000003";
const CYCLE_A: &str = "a3000000-0000-0000-0000-000000000001";
const CYCLE_B: &str = "a3000000-0000-0000-0000-000000000002";
const SELF_LOOP: &str = "a4000000-0000-0000-0000-000000000001";
const FOREIGN: &str = "b2000000-0000-0000-0000-000000000001";
const MISSING: &str = "a5000000-0000-0000-0000-000000000001";
const RUN: &str = "30000000-0000-0000-0000-000000000001";
const MACHINE: &str = "60000000-0000-0000-0000-000000000001";

fn id(value: &str) -> Uuid {
    Uuid::parse_str(value).expect("valid fixture UUID")
}

fn seed_sql() -> String {
    format!(
        r#"
INSERT INTO users (id, email, name, password_hash)
VALUES ('50000000-0000-0000-0000-000000000001', 'sessions-fixture@example.test', 'Fixture', 'synthetic');
INSERT INTO machines (id, hostname, owner_user_id)
VALUES ('{MACHINE}', 'sessions-fixture', '50000000-0000-0000-0000-000000000001');
INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'lookup-a'), ('{OTHER_PROJECT}', 'lookup-b');
INSERT INTO sessions
    (id, external_id, source, project_id, machine_id, seq_num, terminal_context, status_line)
SELECT seed.id::uuid, seed.external_id, 'codex', seed.project_id::uuid,
       '{MACHINE}', seed.seq, seed.context::jsonb, seed.line
FROM (VALUES
    ('{FIRST}', 'known', '{PROJECT}', 7, '{{"parent_pid":7001,"tty":"/dev/pts/1"}}', 'fixture ready'),
    ('{CHILD}', 'child', '{PROJECT}', 8, '{{"parent_pid":7002,"tty":"/dev/pts/2"}}', NULL),
    ('{GRANDCHILD}', 'grandchild', '{PROJECT}', 9, '{{"parent_pid":7002,"tty":"/dev/pts/2"}}', NULL),
    ('{FOREIGN}', 'known', '{OTHER_PROJECT}', 7, '{{"parent_pid":7001,"tty":"/dev/pts/1"}}', NULL)
) AS seed(id, external_id, project_id, seq, context, line);
UPDATE sessions SET parent_session_id = '{FIRST}' WHERE id = '{CHILD}';
UPDATE sessions SET parent_session_id = '{CHILD}' WHERE id = '{GRANDCHILD}';
"#
    )
}

fn with_fixture(extra: &str, test: impl AsyncFnOnce(&Pool) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let db = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    {
        let mut setup = connect_readwrite_without_grant(db.url())?;
        setup.batch_execute(&seed_sql())?;
        setup.batch_execute(extra)?;
    }
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-lookup-fixture".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(test(&pool));
    drop(pool);
    db.teardown()?;
    result
}

#[test]
fn lookup_services_match_current_and_terminal() -> Result<()> {
    // Canonical duplicates cannot be inserted under the installed unique index.
    // This isolated clone exercises the storage error surfaced by the lookup.
    let duplicate = format!(
        "DROP INDEX idx_sessions_unique;
         INSERT INTO sessions (id, external_id, source, project_id, machine_id, seq_num)
         VALUES ('a6000000-0000-0000-0000-000000000001', 'duplicate', 'codex', '{PROJECT}', '{MACHINE}', 21),
                ('a6000000-0000-0000-0000-000000000002', 'duplicate', 'codex', '{PROJECT}', '{MACHINE}', 22);"
    );
    with_fixture(&duplicate, async |pool| {
        pool.transaction(None, async |tx| -> Result<()> {
            let project = id(PROJECT);
            let found = find_current(tx, "known", project, "codex").await?;
            assert_eq!(
                found.map(|row| row.id),
                Some(id(FIRST)),
                "find current session"
            );
            let terminal = json!({"tty": "/dev/pts/1"});
            let found =
                find_by_terminal_context(tx, project, &json!(7001), terminal.as_object()).await?;
            assert_eq!(
                found.map(|row| row.id),
                Some(id(FIRST)),
                "unique terminal match"
            );
            assert!(
                find_current(tx, "known", project, "claude")
                    .await?
                    .is_none()
            );
            assert!(
                find_current(tx, "unknown", project, "codex")
                    .await?
                    .is_none()
            );
            assert!(matches!(
                find_current(tx, "duplicate", project, "codex").await,
                Err(LookupError::AmbiguousCurrent)
            ));
            assert!(
                find_by_terminal_context(tx, project, &json!(7003), None)
                    .await?
                    .is_none()
            );
            let tied = json!({"tty": "/dev/pts/2"});
            let shared =
                find_by_terminal_context(tx, project, &json!(7002), tied.as_object()).await?;
            assert!(
                shared.is_none(),
                "equally scored candidates remain unresolved"
            );
            assert!(matches!(
                find_by_terminal_context(tx, project, &json!(true), None).await,
                Err(LookupError::InvalidParentPid)
            ));
            Ok(())
        })
        .await
    })
}

#[test]
fn scoped_refs_match_python() -> Result<()> {
    with_fixture("", async |pool| {
        pool.transaction(None, async |tx| -> Result<()> {
            let project = Some(id(PROJECT));
            for reference in ["#7", "7"] {
                assert_eq!(
                    resolve_session_ref(tx, reference, project).await?,
                    SessionReference::Found(id(FIRST))
                );
            }
            assert_eq!(
                resolve_session_ref(tx, "lookup-b#7", project).await?,
                SessionReference::Found(id(FOREIGN))
            );
            assert_eq!(
                resolve_session_ref(tx, FIRST, None).await?,
                SessionReference::Found(id(FIRST))
            );
            assert!(matches!(
                resolve_session_ref(tx, "unknown-project#7", project).await?,
                SessionReference::UnknownProject(_)
            ));
            assert_eq!(
                resolve_session_ref(tx, "#90", project).await?,
                SessionReference::NotFound
            );
            assert_eq!(
                resolve_session_ref(tx, "#7", None).await?,
                SessionReference::ProjectRequired
            );
            let result = resolve_session_ref(tx, "a2000000", project).await?;
            let SessionReference::Ambiguous(mut ids) = result else {
                panic!("expected an ambiguous prefix, received {result:?}");
            };
            ids.sort_unstable();
            assert_eq!(ids, [id(FIRST), id(CHILD), id(GRANDCHILD)]);
            Ok(())
        })
        .await
    })
}

#[test]
fn session_rows_select_and_lock() -> Result<()> {
    let run = format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, prompt)
         VALUES ('{RUN}', '{MACHINE}', '{FIRST}', '{CHILD}', 'codex', 'lookup fixture');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{CHILD}';"
    );
    with_fixture(&run, async |pool| {
        const UPDATE: &str = "WITH selected AS (
            SELECT id FROM sessions WHERE id = $1::text::uuid FOR UPDATE NOWAIT
        ) UPDATE sessions SET status_line = 'updated' FROM selected WHERE sessions.id = selected.id";

        let competitor = pool.get().await?;
        pool.transaction(None, async |tx| -> Result<()> {
            let found = session_rows(
                tx,
                SessionSelector::SessionIds(&[id(FIRST)]),
                RowLock::ForUpdate,
            )
            .await?;
            assert_eq!(
                found.iter().map(|row| row.id).collect::<Vec<_>>(),
                [id(FIRST)],
                "select by session ID"
            );
            assert_eq!(found[0].status_line.as_deref(), Some("fixture ready"));
            let found =
                session_rows(tx, SessionSelector::AgentRunIds(&[id(RUN)]), RowLock::None).await?;
            assert_eq!(
                found.iter().map(|row| row.id).collect::<Vec<_>>(),
                [id(CHILD)],
                "select by agent run ID"
            );
            let error = competitor
                .execute(UPDATE, &[&FIRST])
                .await
                .expect_err("row is locked");
            assert_eq!(error.code().map(|code| code.code()), Some("55P03"));
            Ok(())
        })
        .await?;
        assert_eq!(
            competitor.execute(UPDATE, &[&FIRST]).await?,
            1,
            "commit releases the lock"
        );
        Ok(())
    })
}

#[test]
fn ancestor_excludes_self_and_cycles() -> Result<()> {
    let lineage = format!(
        "ALTER TABLE sessions DROP CONSTRAINT sessions_parent_session_not_self;
         INSERT INTO sessions (id, external_id, source, project_id, machine_id)
         VALUES ('{CYCLE_A}', 'cycle-a', 'codex', '{PROJECT}', '{MACHINE}'),
                ('{CYCLE_B}', 'cycle-b', 'codex', '{PROJECT}', '{MACHINE}'),
                ('{SELF_LOOP}', 'self-loop', 'codex', '{PROJECT}', '{MACHINE}');
         UPDATE sessions SET parent_session_id = '{CYCLE_B}' WHERE id = '{CYCLE_A}';
         UPDATE sessions SET parent_session_id = '{CYCLE_A}' WHERE id = '{CYCLE_B}';
         UPDATE sessions SET parent_session_id = id WHERE id = '{SELF_LOOP}';"
    );
    with_fixture(&lineage, async |pool| {
        pool.transaction(None, async |tx| -> Result<()> {
            assert!(
                is_ancestor(tx, id(FIRST), id(CHILD)).await?,
                "direct ancestor"
            );
            assert!(
                is_ancestor(tx, id(FIRST), id(GRANDCHILD)).await?,
                "deep ancestor"
            );
            assert!(
                is_ancestor(tx, id(CYCLE_B), id(CYCLE_A)).await?,
                "ancestor before repeat"
            );
            assert!(!is_ancestor(tx, id(CYCLE_A), id(CYCLE_A)).await?);
            assert!(!is_ancestor(tx, id(SELF_LOOP), id(SELF_LOOP)).await?);
            assert!(!is_ancestor(tx, id(FIRST), id(CYCLE_A)).await?);
            assert!(!is_ancestor(tx, id(FIRST), Uuid::nil()).await?);
            assert!(!is_ancestor(tx, id(FOREIGN), id(CHILD)).await?);
            Ok(())
        })
        .await
    })
}

#[test]
fn a_dead_parent_maps_to_its_nearest_live_ancestor() -> Result<()> {
    with_fixture("", async |pool| {
        pool.transaction(None, async |tx| -> Result<()> {
            // Uncommitted, so only a walk inside this transaction sees CHILD as dead.
            tx.execute(
                "UPDATE sessions SET status = 'deleted' WHERE id = $1",
                &[&id(CHILD)],
            )
            .await?;
            let resolved =
                nearest_live_parent_ids(tx, vec![id(CHILD), id(FIRST), id(MISSING)]).await?;
            assert_eq!(
                resolved,
                HashMap::from([
                    (id(CHILD), Some(id(FIRST))),
                    (id(FIRST), Some(id(FIRST))),
                    (id(MISSING), Some(id(MISSING))),
                ]),
                "a dead parent maps to its live parent; a live or missing row keeps its ID"
            );
            Ok(())
        })
        .await
    })
}

#[test]
fn another_projects_parent_still_resolves() -> Result<()> {
    let crossing = format!(
        "UPDATE sessions SET status = 'expired', parent_session_id = '{FOREIGN}'
         WHERE id = '{CHILD}';"
    );
    with_fixture(&crossing, async |pool| {
        pool.transaction(None, async |tx| -> Result<()> {
            let resolved = nearest_live_parent_ids(tx, vec![id(CHILD), id(FOREIGN)]).await?;
            assert_eq!(
                resolved,
                HashMap::from([
                    (id(CHILD), Some(id(FOREIGN))),
                    (id(FOREIGN), Some(id(FOREIGN))),
                ]),
                "the walk crosses into another project's live ancestor"
            );
            Ok(())
        })
        .await
    })
}
