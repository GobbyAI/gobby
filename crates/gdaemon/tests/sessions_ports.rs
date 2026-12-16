//! Sessions owner reads backed by synthetic rows in an isolated hub database, and the
//! dormancy and placement of the sessions family's native periodic steps.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::bootstrap::RouteBackend;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::registry::{activation_plan, selectable};
use gobby_daemon::hook_activation_reconcile::{TerminalPickup, TerminalPickupBackfill};
use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeEntry};
use gobby_daemon::periodic::{SegmentSpec, steps};
use gobby_daemon::sessions_ports::{
    CheckoutCommitCountRead, PoolContextOverridesRead, PoolMemoryRead, PoolPipelinesRead,
    PoolSessionVariablesRead, PoolSkillsRead, PoolTerminalPickup, PoolVariableDefaultsRead,
};
use gobby_sessions::git_views::{CheckoutRead, CheckoutSession, Workspace};
use gobby_sessions::owner::{CommitCountRead, ContextOverridesRead};
use gobby_sessions::ports::{
    MemoryRead, PipelinesRead, ProjectScope, SessionVariablesRead, SkillsRead, VariableDefaultsRead,
};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

use super::fixture_database::migrated_database;

const HOME: &str = "81000000-0000-4000-8000-000000000001";
const AWAY: &str = "81000000-0000-4000-8000-000000000002";
const USER: &str = "82000000-0000-4000-8000-000000000001";
const MACHINE: &str = "83000000-0000-4000-8000-000000000001";
const FIRST: &str = "84000000-0000-4000-8000-000000000001";
const SECOND: &str = "84000000-0000-4000-8000-000000000002";
const INACTIVE: &str = "84000000-0000-4000-8000-000000000003";
const FOREIGN: &str = "84000000-0000-4000-8000-000000000004";
const EMPTY: &str = "84000000-0000-4000-8000-000000000005";
const OTHER_MACHINE: &str = "83000000-0000-4000-8000-000000000002";
const REMOTE: &str = "84000000-0000-4000-8000-000000000006";

#[test]
fn sessions_ports_preserve_owner_reads() -> anyhow::Result<()> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    {
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(&format!(r#"
            INSERT INTO users (id, email, name, password_hash)
            VALUES ('{USER}', 'sessions-ports@example.test', 'Synthetic', 'synthetic');
            INSERT INTO machines (id, hostname, owner_user_id)
            VALUES ('{MACHINE}', 'sessions-ports', '{USER}');
            INSERT INTO projects (id, name)
            VALUES ('{HOME}', 'ports-home'), ('{AWAY}', 'ports-away');
            INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
            SELECT row_id::uuid, row_id, '{MACHINE}', 'claude', project_id::uuid, seq
            FROM (VALUES ('{FIRST}', '{HOME}', 1), ('{SECOND}', '{HOME}', 2),
                         ('{INACTIVE}', '{HOME}', 3), ('{FOREIGN}', '{AWAY}', 1),
                         ('{EMPTY}', '{HOME}', 4)) AS rows(row_id, project_id, seq);

            INSERT INTO memories (id, project_id, content, source_session_id, deleted_at)
            SELECT gen_random_uuid(), project_id::uuid, 'synthetic memory', session_id::uuid, deleted_at
            FROM (VALUES ('{HOME}', '{FIRST}', NULL::timestamptz),
                         ('{HOME}', '{FIRST}', now()),
                         ('{AWAY}', '{FIRST}', NULL),
                         ('{HOME}', '{SECOND}', NULL),
                         ('{HOME}', NULL, NULL)) AS rows(project_id, session_id, deleted_at);

            INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, session_id)
            SELECT gen_random_uuid(), 'synthetic-flow', project_id::uuid, status, session_id::uuid
            FROM (VALUES ('{HOME}', 'pending', '{FIRST}'),
                         ('{HOME}', 'running', '{FIRST}'),
                         ('{HOME}', 'waiting_approval', '{SECOND}'),
                         ('{HOME}', 'completed', '{INACTIVE}'),
                         ('{HOME}', 'failed', '{INACTIVE}'),
                         ('{HOME}', 'cancelled', '{INACTIVE}'),
                         ('{AWAY}', 'running', '{FOREIGN}'),
                         ('{HOME}', 'pending', NULL)) AS rows(project_id, status, session_id);

            INSERT INTO session_skills (session_id, skill_name)
            VALUES ('{FIRST}', 'synthetic-alpha'), ('{FIRST}', 'synthetic-beta'),
                   ('{SECOND}', 'synthetic-alpha'), ('{FOREIGN}', 'synthetic-gamma');
        "#))?;
    }

    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-ports".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let first = Uuid::parse_str(FIRST)?;
    let second = Uuid::parse_str(SECOND)?;
    let inactive = Uuid::parse_str(INACTIVE)?;
    let empty = Uuid::parse_str(EMPTY)?;
    let foreign = Uuid::parse_str(FOREIGN)?;
    let home = ProjectScope::Confined(Uuid::parse_str(HOME)?);
    let away = ProjectScope::Confined(Uuid::parse_str(AWAY)?);

    let actual = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let memory = PoolMemoryRead(Arc::clone(&pool));
            let skills = PoolSkillsRead(Arc::clone(&pool));
            let pipelines = PoolPipelinesRead(pool);
            let counts = [
                memory
                    .memories_created(first, ProjectScope::Unconfined)
                    .await,
                memory.memories_created(first, home).await,
                memory.memories_created(first, away).await,
                memory.memories_created(second, home).await,
                memory.memories_created(empty, home).await,
            ];
            // Python's distinct count; confined to another project, a session counts nothing.
            let skills_used = [
                skills.skills_used(first, ProjectScope::Unconfined).await,
                skills.skills_used(first, home).await,
                skills.skills_used(first, away).await,
                skills.skills_used(second, home).await,
                skills.skills_used(foreign, away).await,
                skills.skills_used(foreign, home).await,
                skills.skills_used(empty, home).await,
            ];
            let active = pipelines
                .active_execution_sessions(&[second, inactive, first, empty, first])
                .await;
            let no_sessions = pipelines.active_execution_sessions(&[]).await;
            (counts, skills_used, active, no_sessions)
        });
    database.teardown()?;

    let (counts, skills_used, active, no_sessions) = actual;
    let counts = counts.into_iter().collect::<Result<Vec<_>, _>>()?;
    let skills_used = skills_used.into_iter().collect::<Result<Vec<_>, _>>()?;
    let mut active = active?;
    active.sort_unstable(); // Python reduces these rows to a set, without SQL ordering.
    assert_eq!(
        (counts, skills_used, active, no_sessions?),
        (
            vec![3, 2, 1, 1, 0],
            vec![2, 2, 0, 1, 1, 0, 0],
            vec![first, second],
            vec![]
        )
    );
    Ok(())
}

/// One repository serves every project's primary checkout on `MACHINE` and none elsewhere.
struct RepositoryCheckouts(PathBuf);

impl CheckoutRead for RepositoryCheckouts {
    fn isolated_workspace(
        &self,
        _: CheckoutSession,
        _: ProjectScope,
    ) -> BoxFut<'_, Result<Vec<Workspace>, DomainError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn primary_checkout(
        &self,
        _: Uuid,
        machine_id: Uuid,
    ) -> BoxFut<'_, Result<Option<PathBuf>, DomainError>> {
        let local = machine_id.to_string() == MACHINE;
        Box::pin(async move { Ok(local.then(|| self.0.clone())) })
    }
}

/// Git in `repo` dated `date`, without the machine's Git configuration.
fn git(repo: &Path, args: &[&str], date: &str) -> anyhow::Result<()> {
    let output = Command::new("git")
        .env_clear()
        .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "")
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .current_dir(repo)
        .args([
            "-c",
            "user.name=Sessions Ports",
            "-c",
            "user.email=ports@example.test",
        ])
        .args(["-c", "commit.gpgSign=false"])
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn sessions_ports_read_variables_and_commit_counts() -> anyhow::Result<()> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    {
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(&format!(
            r#"
            INSERT INTO users (id, email, name, password_hash)
            VALUES ('{USER}', 'sessions-ports@example.test', 'Synthetic', 'synthetic');
            INSERT INTO machines (id, hostname, owner_user_id)
            VALUES ('{MACHINE}', 'sessions-ports', '{USER}'),
                   ('{OTHER_MACHINE}', 'sessions-ports-other', '{USER}');
            INSERT INTO projects (id, name)
            VALUES ('{HOME}', 'ports-home'), ('{AWAY}', 'ports-away');
            INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                  created_at, updated_at)
            SELECT row_id::uuid, row_id, machine_id::uuid, 'claude', project_id::uuid, seq,
                   '2026-11-01T18:10:00Z', '2026-11-01T18:20:00Z'
            FROM (VALUES ('{FIRST}', '{MACHINE}', '{HOME}', 1),
                         ('{SECOND}', '{MACHINE}', '{HOME}', 2),
                         ('{FOREIGN}', '{MACHINE}', '{AWAY}', 1),
                         ('{REMOTE}', '{OTHER_MACHINE}', '{HOME}', 3))
                 AS rows(row_id, machine_id, project_id, seq);

            INSERT INTO session_variable_defaults
                (id, project_id, name, default_value, enabled, deleted_at)
            SELECT gen_random_uuid(), project_id::uuid, name, value::jsonb, enabled, deleted_at
            FROM (VALUES (NULL::text, 'synthetic_shared', '"global"', TRUE, NULL::timestamptz),
                         ('{HOME}', 'synthetic_shared', '"home"', TRUE, NULL),
                         (NULL, 'synthetic_global', '1', TRUE, NULL),
                         (NULL, 'synthetic_listed', '"[1, 2]"', TRUE, NULL),
                         (NULL, 'synthetic_unset', NULL, TRUE, NULL),
                         ('{AWAY}', 'synthetic_away', 'true', TRUE, NULL),
                         (NULL, 'synthetic_disabled', '2', FALSE, NULL),
                         (NULL, 'synthetic_deleted', '3', TRUE, now()))
                 AS rows(project_id, name, value, enabled, deleted_at);

            INSERT INTO session_variables (session_id, variables)
            VALUES ('{FIRST}', '{{"synthetic_shared": "stored", "synthetic_stored": [true]}}'),
                   ('{SECOND}', '["not", "an", "object"]');
        "#
        ))?;
    }

    // The commits before and after the session's window fall outside it; the two inside count.
    let repo = tempfile::tempdir()?;
    git(repo.path(), &["init", "-q"], "2026-11-01T18:00:00Z")?;
    for minute in ["00", "12", "18", "30"] {
        let date = format!("2026-11-01T18:{minute}:00Z");
        git(
            repo.path(),
            &["commit", "--allow-empty", "-qm", minute],
            &date,
        )?;
    }

    let settings = || PoolSettings {
        max_size: 2,
        application_name: "gobby-gdaemon-sessions-ports".into(),
        acquire_timeout: Duration::from_secs(1),
    };
    let pool = Arc::new(Pool::build(database.url(), settings())?);
    let (hub, _) = url.rsplit_once('/').expect("the hub URL names a database");
    let absent = Arc::new(Pool::build(
        &format!("{hub}/gobby_sessions_ports_absent"),
        settings(),
    )?);
    let ids = [FIRST, SECOND, FOREIGN, REMOTE].map(|id| Uuid::parse_str(id).expect("fixture id"));
    let home = ProjectScope::Confined(Uuid::parse_str(HOME)?);
    let away = ProjectScope::Confined(Uuid::parse_str(AWAY)?);
    let commits = CheckoutCommitCountRead {
        serving_machine: Uuid::parse_str(MACHINE)?,
        checkouts: Arc::new(RepositoryCheckouts(repo.path().to_path_buf())),
    };

    let actual = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let rows = pool
                .transaction(None, async |tx| {
                    session_rows(tx, SessionSelector::SessionIds(&ids), RowLock::None).await
                })
                .await?;
            let row = |id: Uuid| rows.iter().find(|row| row.id == id).expect("seeded row");
            let [first, second, foreign, remote] = ids.map(row);
            let defaults = PoolVariableDefaultsRead(Arc::clone(&pool));
            let stored = PoolSessionVariablesRead(Arc::clone(&pool));
            let variables = [
                defaults.defaults(first).await?,
                defaults.defaults(foreign).await?,
                stored.stored_variables(first.id).await?,
                stored.stored_variables(second.id).await?,
                stored.stored_variables(foreign.id).await?,
            ];
            // Python reads no variables when its hub cannot answer; the detail read
            // fails only on an Internal class, so an unreachable hub is Unavailable.
            let unreachable = [
                PoolVariableDefaultsRead(Arc::clone(&absent))
                    .defaults(first)
                    .await
                    .map_err(|error| error.class()),
                PoolSessionVariablesRead(absent)
                    .stored_variables(first.id)
                    .await
                    .map_err(|error| error.class()),
            ];
            let counts = [
                commits
                    .commit_count(first, ProjectScope::Unconfined)
                    .await?,
                commits.commit_count(first, home).await?,
                commits.commit_count(first, away).await?,
                commits
                    .commit_count(foreign, ProjectScope::Unconfined)
                    .await?,
                commits.commit_count(foreign, home).await?,
                commits
                    .commit_count(remote, ProjectScope::Unconfined)
                    .await?,
            ];
            anyhow::Ok((variables, unreachable, counts))
        });
    database.teardown()?;

    let (variables, unreachable, counts) = actual?;
    let variables = variables.map(Value::Object);
    assert_eq!(
        (variables, unreachable, counts),
        (
            [
                json!({"synthetic_global": 1, "synthetic_listed": [1, 2],
                       "synthetic_shared": "home", "synthetic_unset": null}),
                json!({"synthetic_away": true, "synthetic_global": 1, "synthetic_listed": [1, 2],
                       "synthetic_shared": "global", "synthetic_unset": null}),
                json!({"synthetic_shared": "stored", "synthetic_stored": [true]}),
                json!({}),
                json!({}),
            ],
            [
                Err(DomainErrorClass::Unavailable),
                Err(DomainErrorClass::Unavailable)
            ],
            [2, 2, 0, 2, 0, 0],
        )
    );
    Ok(())
}

const BLANK: &str = "85000000-0000-4000-8000-000000000001";
const EMPTY_TEXT: &str = "85000000-0000-4000-8000-000000000002";
const PARTIAL: &str = "85000000-0000-4000-8000-000000000003";
const FULL: &str = "85000000-0000-4000-8000-000000000004";
const EXPIRED: &str = "85000000-0000-4000-8000-000000000005";
const DELETED: &str = "85000000-0000-4000-8000-000000000006";
const SCOPED: &str = "85000000-0000-4000-8000-000000000007";
const MISSING: &str = "85000000-0000-4000-8000-000000000008";
const RUN: &str = "86000000-0000-4000-8000-000000000001";
const OTHER_RUN: &str = "86000000-0000-4000-8000-000000000002";

/// A session's pickup columns, and whether its `updated_at` moved past the seeded time.
type PickupRow = (Option<String>, Option<Uuid>, Option<String>, bool);

#[test]
fn sessions_ports_backfill_terminal_pickup() -> anyhow::Result<()> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    {
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(&format!(
            r#"
            INSERT INTO users (id, email, name, password_hash)
            VALUES ('{USER}', 'sessions-pickup@example.test', 'Synthetic', 'synthetic');
            INSERT INTO machines (id, hostname, owner_user_id)
            VALUES ('{MACHINE}', 'sessions-pickup', '{USER}'),
                   ('{OTHER_MACHINE}', 'sessions-pickup-other', '{USER}');
            INSERT INTO projects (id, name)
            VALUES ('{HOME}', 'pickup-home'), ('{AWAY}', 'pickup-away');
            INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                  status, workflow_name, original_prompt,
                                  created_at, updated_at)
            SELECT row_id::uuid, row_id, '{MACHINE}', 'claude', '{HOME}', seq,
                   status, workflow_name, original_prompt,
                   '2026-11-01T18:10:00Z', '2026-11-01T18:20:00Z'
            FROM (VALUES ('{BLANK}', 1, 'active', NULL, NULL),
                         ('{EMPTY_TEXT}', 2, NULL, '', ''),
                         ('{PARTIAL}', 3, 'paused', 'synthetic-kept', NULL),
                         ('{FULL}', 4, 'active', 'synthetic-kept', 'synthetic kept prompt'),
                         ('{EXPIRED}', 5, 'expired', NULL, NULL),
                         ('{DELETED}', 6, 'deleted', NULL, NULL),
                         ('{SCOPED}', 7, 'active', NULL, NULL))
                 AS rows(row_id, seq, status, workflow_name, original_prompt);
            INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
            VALUES ('{RUN}', '{MACHINE}', '{BLANK}', 'claude', 'synthetic', 'running'),
                   ('{OTHER_RUN}', '{MACHINE}', '{BLANK}', 'claude', 'synthetic', 'running');
            UPDATE sessions SET agent_run_id = '{OTHER_RUN}', updated_at = '2026-11-01T18:20:00Z'
            WHERE id IN ('{PARTIAL}', '{FULL}');
        "#
        ))?;
    }

    let settings = || PoolSettings {
        max_size: 2,
        application_name: "gobby-gdaemon-sessions-pickup".into(),
        acquire_timeout: Duration::from_secs(1),
    };
    let pool = Arc::new(Pool::build(database.url(), settings())?);
    let (hub, _) = url.rsplit_once('/').expect("the hub URL names a database");
    let absent = Arc::new(Pool::build(
        &format!("{hub}/gobby_sessions_pickup_absent"),
        settings(),
    )?);
    let id = |id: &str| Uuid::parse_str(id).expect("fixture id");
    let (machine, other_machine) = (id(MACHINE), id(OTHER_MACHINE));
    let (home, away) = (id(HOME), id(AWAY));
    let pickup = || TerminalPickup {
        workflow_name: Some("synthetic-picked".into()),
        agent_run_id: id(RUN),
        original_prompt: Some("synthetic picked prompt".into()),
    };

    let actual = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let owner = PoolTerminalPickup(Arc::clone(&pool));
            let mut controls = Vec::new();
            for (machine, project, session) in [
                (machine, home, FULL),
                (machine, home, EXPIRED),
                (machine, home, DELETED),
                (other_machine, home, SCOPED),
                (machine, away, SCOPED),
                (machine, home, MISSING),
            ] {
                controls.push(
                    owner
                        .backfill(machine, project, id(session), pickup())
                        .await?,
                );
            }
            let mut fills = Vec::new();
            for session in [BLANK, EMPTY_TEXT, PARTIAL] {
                fills.push(owner.backfill(machine, home, id(session), pickup()).await?);
            }
            let unreachable = PoolTerminalPickup(absent)
                .backfill(machine, home, id(BLANK), pickup())
                .await
                .map_err(|error| error.class());
            let ids = [BLANK, EMPTY_TEXT, PARTIAL, FULL, EXPIRED, DELETED, SCOPED].map(id);
            let rows = pool
                .transaction(None, async |tx| {
                    let mut rows = BTreeMap::new();
                    for row in tx
                        .query(
                            "SELECT id, workflow_name, agent_run_id, original_prompt,
                                    updated_at > '2026-11-01T18:20:00Z'
                             FROM sessions WHERE id = ANY($1)",
                            &[&ids.as_slice()],
                        )
                        .await?
                    {
                        let id: Uuid = row.try_get(0)?;
                        let picked: PickupRow = (
                            row.try_get(1)?,
                            row.try_get(2)?,
                            row.try_get(3)?,
                            row.try_get(4)?,
                        );
                        rows.insert(id, picked);
                    }
                    Ok::<_, TransactionError>(rows)
                })
                .await?;
            anyhow::Ok((controls, fills, unreachable, rows))
        });
    database.teardown()?;

    let (controls, fills, unreachable, rows) = actual?;
    let row = |session: &str| rows.get(&id(session)).cloned().expect("seeded row");
    let text = |value: &str| Some(value.to_owned());
    let untouched = (None, None, None, false);

    // Controls: an already-full row, a terminal row, a row outside the admitted machine or
    // project, and an absent row each answer false and keep the row and its updated_at.
    assert_eq!(
        (controls, [FULL, EXPIRED, DELETED, SCOPED].map(row)),
        (
            vec![false; 6],
            [
                (
                    text("synthetic-kept"),
                    Some(id(OTHER_RUN)),
                    text("synthetic kept prompt"),
                    false
                ),
                untouched.clone(),
                untouched.clone(),
                untouched,
            ],
        )
    );
    // Fills: each empty column (NULL or '') takes the run's value, a filled column keeps its
    // own, and updated_at moves only with the change. An unreachable hub is an error, never
    // a silent no-change.
    assert_eq!(
        (unreachable, fills, [BLANK, EMPTY_TEXT, PARTIAL].map(row)),
        (
            Err(DomainErrorClass::Internal),
            vec![true; 3],
            [
                (
                    text("synthetic-picked"),
                    Some(id(RUN)),
                    text("synthetic picked prompt"),
                    true
                ),
                (
                    text("synthetic-picked"),
                    Some(id(RUN)),
                    text("synthetic picked prompt"),
                    true
                ),
                (
                    text("synthetic-kept"),
                    Some(id(OTHER_RUN)),
                    text("synthetic picked prompt"),
                    true
                ),
            ],
        )
    );
    Ok(())
}

type Overrides = Vec<(String, i32)>;

fn overrides(pairs: &[(&str, i32)]) -> Overrides {
    pairs
        .iter()
        .map(|(model, window)| ((*model).to_owned(), *window))
        .collect()
}

/// Python's live `context_window_overrides`: stored rows in key order, the placeholder
/// decoded, values coerced as pydantic's lax `int`; a failed refresh keeps the last good.
#[test]
fn sessions_ports_read_context_window_overrides() -> anyhow::Result<()> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let settings = || PoolSettings {
        max_size: 2,
        application_name: "gobby-gdaemon-sessions-overrides".into(),
        acquire_timeout: Duration::from_secs(1),
    };
    let pool = Arc::new(Pool::build(database.url(), settings())?);
    let (hub, _) = url.rsplit_once('/').expect("the hub URL names a database");
    let absent = Arc::new(Pool::build(
        &format!("{hub}/gobby_sessions_overrides_absent"),
        settings(),
    )?);
    let mut client = connect_readwrite_without_grant(database.url())?;
    let mut execute = |sql: &str| client.batch_execute(sql);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let owner = PoolContextOverridesRead::new(Arc::clone(&pool));
    let read =
        |owner: &PoolContextOverridesRead| runtime.block_on(owner.context_window_overrides());

    assert_eq!(read(&owner)?, Overrides::new(), "no stored rows");
    execute(
        r#"
        INSERT INTO config_store (key, value) VALUES
            ('context_window_overrides.b-model', '1000'),
            ('context_window_overrides.a%2Emodel', '"2000"'),
            ('context_window_overrides.c-model', '3000.0'),
            ('context_window_overrides.d-model', 'true'),
            ('context_window_overrides.e-model', '" 4_000 "'),
            ('context_window_overridesx.f-model', '5'),
            ('other.context_window_overrides.g-model', '6');
        "#,
    )?;
    let first = overrides(&[
        ("a.model", 2000),
        ("b-model", 1000),
        ("c-model", 3000),
        ("d-model", 1),
        ("e-model", 4000),
    ]);
    assert_eq!(read(&owner)?, first, "key order, decoded, coerced");

    execute(
        r#"
        UPDATE config_store SET value = '1500' WHERE key = 'context_window_overrides.b-model';
        DELETE FROM config_store WHERE key = 'context_window_overrides.c-model';
        INSERT INTO config_store (key, value) VALUES ('context_window_overrides.f-model', '7');
        "#,
    )?;
    let live = overrides(&[
        ("a.model", 2000),
        ("b-model", 1500),
        ("d-model", 1),
        ("e-model", 4000),
        ("f-model", 7),
    ]);
    assert_eq!(read(&owner)?, live, "a change shows on the next read");

    // Each bad row fails the whole read, which answers the last good one, never a part.
    for (label, bad, undo) in [
        (
            "a value that is not an integer",
            "UPDATE config_store SET value = '\"synthetic\"' \
             WHERE key = 'context_window_overrides.f-model'",
            "UPDATE config_store SET value = '7' WHERE key = 'context_window_overrides.f-model'",
        ),
        (
            "a fractional value",
            "UPDATE config_store SET value = '100.5' \
             WHERE key = 'context_window_overrides.f-model'",
            "UPDATE config_store SET value = '7' WHERE key = 'context_window_overrides.f-model'",
        ),
        (
            "a value past i32",
            "UPDATE config_store SET value = '4294967296' \
             WHERE key = 'context_window_overrides.f-model'",
            "UPDATE config_store SET value = '7' WHERE key = 'context_window_overrides.f-model'",
        ),
        (
            "a key with an extra segment",
            "INSERT INTO config_store (key, value) VALUES ('context_window_overrides.x.y', '8')",
            "DELETE FROM config_store WHERE key = 'context_window_overrides.x.y'",
        ),
        (
            "an undecodable placeholder",
            "INSERT INTO config_store (key, value) VALUES ('context_window_overrides.%zz', '9')",
            "DELETE FROM config_store WHERE key = 'context_window_overrides.%zz'",
        ),
        (
            "a failed store read",
            "ALTER TABLE config_store RENAME TO config_store_hidden",
            "ALTER TABLE config_store_hidden RENAME TO config_store",
        ),
    ] {
        execute(bad)?;
        assert_eq!(read(&owner)?, live, "{label} keeps the last good read");
        if label != "a failed store read" {
            let fresh = PoolContextOverridesRead::new(Arc::clone(&pool));
            let refused = read(&fresh).expect_err("no good read yet: a typed failure");
            assert_eq!(refused.class(), DomainErrorClass::Validation, "{label}");
        }
        execute(undo)?;
    }
    assert_eq!(read(&owner)?, live);

    let never = PoolContextOverridesRead::new(absent);
    let refused = read(&never).expect_err("an unreadable store with no good read");
    assert_eq!(refused.class(), DomainErrorClass::Unavailable);
    Ok(())
}

fn sessions_steps() -> Vec<&'static NativeEntry> {
    let entries: Vec<_> = NATIVE_STEPS
        .iter()
        .filter(|entry| entry.family == Some("sessions"))
        .collect();
    assert!(
        entries
            .iter()
            .any(|entry| entry.step == "transcript-processing"),
        "transcript processing is a sessions native step"
    );
    entries
}

/// With no route override the sessions family stays on Proxy, so none of its native steps
/// binds and Python keeps every one of them: each sits behind the sessions cut and is still
/// held by a Python segment of the loop inventory. Which leases bind them when the family
/// is Native is pinned by the periodic lease tests.
#[test]
fn sessions_dormant_python_stays_authoritative() {
    let families = selectable(None, Path::new("/nonexistent/gobby-home"));
    let plan = activation_plan(&families, &BTreeMap::new());
    let mut sessions = plan
        .iter()
        .filter(|entry| entry.family.name() == "sessions");
    let entry = sessions.next().expect("the sessions family is selectable");
    assert!(sessions.next().is_none(), "one sessions activation entry");
    assert_eq!(entry.backend, RouteBackend::Proxy);

    let groups = steps::groups();
    for native in sessions_steps() {
        let step = native.step;
        assert_eq!(
            native.cut.as_ref().map(|cut| cut.id),
            Some("CP-WAVE2-CUT"),
            "{step}"
        );
        let group = groups
            .iter()
            .find(|group| group.group == native.group)
            .unwrap_or_else(|| panic!("{step}: group {} is in the inventory", native.group));
        assert!(
            group.segments.iter().any(|segment| matches!(
                segment,
                SegmentSpec::Python { steps } if steps.iter().any(|held| held == step)
            )),
            "{step}: a Python segment still holds the step"
        );
    }
}

/// Every sessions native step is hub-only: a node lease never binds one, so on a node the
/// worker keeps the step under its own hub-only rule, while hub and standalone leases bind
/// it once the family is Native.
#[test]
fn sessions_placement_matches_hub_node_and_standalone() {
    for native in sessions_steps() {
        assert!(native.hub_only, "{} must be hub-only", native.step);
    }
}
