//! Sessions owner reads backed by synthetic rows in an isolated hub database, and the
//! dormancy and placement of the sessions family's native periodic steps.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::registry::{activation_plan, selectable};
use gobby_daemon::periodic::natives::{NATIVE_STEPS, NativeEntry};
use gobby_daemon::periodic::{SegmentSpec, steps};
use gobby_daemon::sessions_ports::{PoolMemoryRead, PoolPipelinesRead, PoolSkillsRead};
use gobby_sessions::ports::{MemoryRead, PipelinesRead, ProjectScope, SkillsRead};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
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
