use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::detail::{ContextOverrides, session_detail};
use gobby_sessions::list::{
    HttpListFilters, McpListFilters, SessionCursor, list_http_sessions, list_mcp_sessions,
    session_stats,
};
use gobby_sessions::model::{HttpSession, SessionRow, TaskRefs};
use gobby_sessions::owner::{CommitCountRead, DetailOwners, ListOwners};
use gobby_sessions::ports::{
    AgentsRead, MemoryRead, PipelinesRead, ProjectScope, SessionVariablesRead, SkillsRead,
    TaskRead, VariableDefaultsRead, WebChatRead, WebChatResume, Worktree,
};
use gobby_sessions::usage::usage_breakdown;
use gobby_test_support::database::start_migrated_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const PROJECT: Uuid = Uuid::from_u128(0x10000000_0000_0000_0000_000000000001);
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x10000000_0000_0000_0000_000000000002);
const EMPTY_PROJECT: Uuid = Uuid::from_u128(0x10000000_0000_0000_0000_000000000003);
const MACHINE: Uuid = Uuid::from_u128(0x60000000_0000_0000_0000_000000000001);
const AWAY_MACHINE: Uuid = Uuid::from_u128(0x60000000_0000_0000_0000_000000000002);
const FIRST: Uuid = Uuid::from_u128(0xa2000000_0000_0000_0000_000000000001);
const SECOND: Uuid = Uuid::from_u128(0xa2000000_0000_0000_0000_000000000002);
const FOREIGN: Uuid = Uuid::from_u128(0xb2000000_0000_0000_0000_000000000001);
const WORKTREE: Uuid = Uuid::from_u128(0x70000000_0000_0000_0000_000000000001);

type OwnerRead<'a, T> = BoxFut<'a, Result<T, DomainError>>;

#[derive(Default)]
struct ListFixture {
    worktrees: BTreeMap<Uuid, (Uuid, Uuid)>,
    created_tasks: BTreeMap<Uuid, i32>,
    active_runs: Option<Vec<Uuid>>,
    active_pipelines: Option<Vec<Uuid>>,
    web_chat: BTreeMap<Uuid, (bool, bool)>,
    acp: Option<Uuid>,
    closed_tasks: Option<i64>,
}

impl ListFixture {
    fn no_blockers() -> Self {
        Self {
            active_runs: Some(Vec::new()),
            active_pipelines: Some(Vec::new()),
            ..Self::default()
        }
    }

    fn owners(&self) -> ListOwners<'_> {
        ListOwners {
            agents: self,
            tasks: self,
            pipelines: self,
            web_chat: self,
        }
    }
}

fn internal_fault() -> DomainError {
    DomainError::internal(std::io::Error::other("injected fixture read failure"))
}

impl AgentsRead for ListFixture {
    fn active_run_sessions<'a>(&'a self, ids: &'a [Uuid]) -> OwnerRead<'a, Vec<Uuid>> {
        Box::pin(async move {
            let active = self.active_runs.as_ref().ok_or_else(internal_fault)?;
            Ok(ids
                .iter()
                .copied()
                .filter(|id| active.contains(id))
                .collect())
        })
    }

    fn session_run_parent(&self, _: Uuid) -> OwnerRead<'_, Option<Uuid>> {
        Box::pin(async { Ok(None) })
    }

    fn session_worktrees<'a>(
        &'a self,
        ids: &'a [Uuid],
        _: ProjectScope,
    ) -> OwnerRead<'a, BTreeMap<Uuid, Worktree>> {
        Box::pin(async move {
            Ok(ids
                .iter()
                .filter_map(|id| {
                    let (worktree_id, machine_id) = *self.worktrees.get(id)?;
                    Some((
                        *id,
                        Worktree {
                            id: worktree_id,
                            project_id: PROJECT,
                            machine_id,
                            path: PathBuf::from("fixture-worktree"),
                        },
                    ))
                })
                .collect())
        })
    }
}

impl TaskRead for ListFixture {
    fn task_refs_by_session<'a>(
        &'a self,
        ids: &'a [Uuid],
        _: ProjectScope,
    ) -> OwnerRead<'a, BTreeMap<Uuid, TaskRefs>> {
        Box::pin(async move {
            Ok(ids
                .iter()
                .map(|id| {
                    (
                        *id,
                        TaskRefs {
                            claimed_task_refs: Some(Some(Vec::new())),
                            created_task_refs: Some(Some(
                                self.created_tasks.get(id).copied().into_iter().collect(),
                            )),
                            closed_task_refs: Some(Some(Vec::new())),
                        },
                    )
                })
                .collect())
        })
    }

    fn sessions_with_task_refs(&self, task_ref: i32, _: ProjectScope) -> OwnerRead<'_, Vec<Uuid>> {
        Box::pin(async move {
            Ok(self
                .created_tasks
                .iter()
                .filter_map(|(id, task)| (*task == task_ref).then_some(*id))
                .collect())
        })
    }

    fn closed_task_count(&self, _: Uuid, _: ProjectScope) -> OwnerRead<'_, i64> {
        Box::pin(async { self.closed_tasks.ok_or_else(internal_fault) })
    }

    fn checkout_worktree(&self, _: Uuid, _: ProjectScope) -> OwnerRead<'_, Option<Worktree>> {
        Box::pin(async { Ok(None) })
    }
}

impl PipelinesRead for ListFixture {
    fn active_execution_sessions<'a>(&'a self, ids: &'a [Uuid]) -> OwnerRead<'a, Vec<Uuid>> {
        Box::pin(async move {
            let active = self.active_pipelines.as_ref().ok_or_else(internal_fault)?;
            Ok(ids
                .iter()
                .copied()
                .filter(|id| active.contains(id))
                .collect())
        })
    }
}

impl WebChatRead for ListFixture {
    fn resume_candidates<'a>(
        &'a self,
        sessions: &'a [SessionRow],
    ) -> OwnerRead<'a, BTreeMap<Uuid, WebChatResume>> {
        Box::pin(async move {
            Ok(sessions
                .iter()
                .filter_map(|row| {
                    let &(active, resumable) = self.web_chat.get(&row.id)?;
                    let acp = (self.acp == Some(row.id)).then(|| {
                        json!({"provider": "synthetic-acp"})
                            .as_object()
                            .expect("ACP object")
                            .clone()
                    });
                    Some((
                        row.id,
                        WebChatResume {
                            active,
                            resumable,
                            acp,
                        },
                    ))
                })
                .collect())
        })
    }
}

fn with_fixture(seed: &str, test: impl AsyncFnOnce(&Pool) -> Result<()>) -> Result<()> {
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
    connect_readwrite_without_grant(db.url())?.batch_execute(seed)?;
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-sessions-reads-fixture".into(),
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

fn base_seed() -> String {
    format!(
        r"
INSERT INTO users (id, email, name, password_hash)
VALUES ('50000000-0000-0000-0000-000000000001', 'sessions-reads@example.test', 'Fixture', 'synthetic');
INSERT INTO machines (id, hostname, owner_user_id)
VALUES ('{MACHINE}', 'sessions-reads', '50000000-0000-0000-0000-000000000001'),
       ('{AWAY_MACHINE}', 'sessions-reads-away', '50000000-0000-0000-0000-000000000001');
INSERT INTO projects (id, name)
VALUES ('{PROJECT}', 'reads-a'), ('{OTHER_PROJECT}', 'reads-b'), ('{EMPTY_PROJECT}', 'reads-empty');
"
    )
}

fn usage_seed() -> String {
    let base = base_seed();
    format!(
        r"
{base}
INSERT INTO sessions (id, external_id, source, project_id, machine_id) VALUES
    ('{FIRST}', 'usage-first', 'codex', '{PROJECT}', '{MACHINE}'),
    ('{SECOND}', 'usage-second', 'claude', '{PROJECT}', '{MACHINE}'),
    ('{FOREIGN}', 'usage-foreign', 'codex', '{OTHER_PROJECT}', '{MACHINE}');
INSERT INTO token_events (
    session_id, project_id, source, origin, model, model_family, event_at, created_at,
    input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens
) VALUES
    ('{FIRST}', '{PROJECT}', 'codex', 'transcript', 'model-a-1', 'alpha',
     now() - interval '2 hours', now() - interval '3 days', 11, 2, 3, 5),
    ('{FIRST}', '{PROJECT}', 'codex', 'transcript', 'model-a-2', 'alpha',
     now() - interval '3 hours', now() - interval '3 hours', 7, 1, 0, 2),
    ('{SECOND}', '{PROJECT}', 'claude', 'transcript', 'model-without-family', NULL,
     now() - interval '4 hours', now() - interval '4 hours', 4, 6, 2, 0),
    ('{FIRST}', '{PROJECT}', 'codex', 'transcript', 'model-a-1', 'alpha',
     now() - interval '2 days', now() - interval '1 hour', 900, 800, 700, 600),
    ('{FOREIGN}', '{OTHER_PROJECT}', 'codex', 'transcript', 'model-b', 'beta',
     now() - interval '1 hour', now() - interval '1 hour', 100, 70, 90, 50);
"
    )
}

fn usage_bucket(input: i64, output: i64, creation: i64, read: i64, sessions: i64) -> Value {
    json!({
        "input_tokens": input,
        "output_tokens": output,
        "cache_creation_tokens": creation,
        "cache_read_tokens": read,
        "session_count": sessions,
    })
}

#[test]
fn usage_reads_event_windows_and_buckets() -> Result<()> {
    with_fixture(&usage_seed(), async |pool| {
        let alpha = usage_bucket(18, 3, 3, 7, 1);
        let unknown = usage_bucket(4, 6, 2, 0, 1);
        let beta = usage_bucket(100, 70, 90, 50, 1);
        let cases = [
            (
                Some(PROJECT),
                json!({
                    "total_input_tokens": 22, "total_output_tokens": 9,
                    "total_cache_creation_tokens": 5, "total_cache_read_tokens": 7,
                    "session_count": 2, "period_days": 1,
                    "usage_by_model": {"alpha": alpha, "unknown": unknown},
                    "usage_by_source": {"codex": alpha, "claude": unknown},
                }),
            ),
            (
                Some(OTHER_PROJECT),
                json!({
                    "total_input_tokens": 100, "total_output_tokens": 70,
                    "total_cache_creation_tokens": 90, "total_cache_read_tokens": 50,
                    "session_count": 1, "period_days": 1,
                    "usage_by_model": {"beta": beta}, "usage_by_source": {"codex": beta},
                }),
            ),
            (
                None,
                json!({
                    "total_input_tokens": 122, "total_output_tokens": 79,
                    "total_cache_creation_tokens": 95, "total_cache_read_tokens": 57,
                    "session_count": 3, "period_days": 1,
                    "usage_by_model": {"alpha": alpha, "unknown": unknown, "beta": beta},
                    "usage_by_source": {"codex": usage_bucket(118, 73, 93, 57, 2), "claude": unknown},
                }),
            ),
            (
                Some(EMPTY_PROJECT),
                json!({
                    "total_input_tokens": 0, "total_output_tokens": 0,
                    "total_cache_creation_tokens": 0, "total_cache_read_tokens": 0,
                    "session_count": 0, "period_days": 1,
                    "usage_by_model": {}, "usage_by_source": {},
                }),
            ),
        ];
        pool.transaction(None, async |tx| -> Result<()> {
            for (project, expected) in cases {
                let actual = usage_breakdown(tx, project, 1).await?;
                assert_eq!(
                    serde_json::to_value(actual)?,
                    expected,
                    "project {project:?}"
                );
            }
            Ok(())
        })
        .await
    })
}

fn timestamp(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("fixture timestamp")
        .to_utc()
}

fn three_session_seed() -> String {
    let base = base_seed();
    format!(
        r"
{base}
INSERT INTO sessions (id, external_id, source, project_id, machine_id, status, seq_num, updated_at) VALUES
    ('{FIRST}', 'list-first', 'codex', '{PROJECT}', '{MACHINE}', 'active', 7, '2026-11-01T10:00:00Z'),
    ('{SECOND}', 'list-second', 'claude', '{PROJECT}', '{MACHINE}', 'expired', 8, '2026-11-01T11:00:00Z'),
    ('{FOREIGN}', 'list-foreign', 'grok', '{OTHER_PROJECT}', '{MACHINE}', 'active', 7, '2026-11-01T12:00:00Z');
"
    )
}

#[test]
fn session_stats_preserves_status_and_source_buckets() -> Result<()> {
    with_fixture(&three_session_seed(), async |pool| {
        let stats = session_stats(pool, Some(PROJECT)).await?;
        assert_eq!(
            serde_json::to_value(stats)?,
            json!({
                "total": 2, "by_status": {"active": 1, "expired": 1},
                "by_source": {"codex": 1, "claude": 1}, "project_id": PROJECT,
            })
        );
        let empty = session_stats(pool, Some(EMPTY_PROJECT)).await?;
        assert_eq!(
            serde_json::to_value(empty)?,
            json!({
                "total": 0, "by_status": {}, "by_source": {}, "project_id": EMPTY_PROJECT,
            })
        );
        Ok(())
    })
}

#[test]
fn mcp_list_preserves_agent_type_total_and_brief_projection() -> Result<()> {
    let seed = three_session_seed();
    let seed = format!(
        r#"{seed}
UPDATE sessions SET status = 'active' WHERE id = '{SECOND}';
INSERT INTO sessions (id, external_id, source, project_id, machine_id, seq_num, updated_at)
VALUES ('a2000000-0000-0000-0000-000000000003', 'list-other-type', 'codex', '{PROJECT}', '{MACHINE}', 9, '2026-11-01T13:00:00Z');
INSERT INTO session_variables (session_id, variables) VALUES
    ('{FIRST}', '{{"_agent_type":"synthetic-type"}}'),
    ('{SECOND}', '{{"_agent_type":"synthetic-type"}}'),
    ('a2000000-0000-0000-0000-000000000003', '{{"_agent_type":"synthetic-other"}}');"#
    );
    with_fixture(&seed, async |pool| {
        let filters = McpListFilters {
            project_id: Some(PROJECT),
            status: Some("active".into()),
            agent_type: Some("synthetic-type".into()),
            ..McpListFilters::default()
        };
        let page = list_mcp_sessions(pool, &filters, 1, &ListFixture::no_blockers()).await?;
        assert_eq!(page.count, 1);
        assert_eq!(page.total, 2);
        assert_eq!(page.limit, 1);
        assert_eq!(
            page.warning,
            Some(concat!(
                "list_sessions(status='active', limit=1) will NOT reliably get YOUR session_id! ",
                "Multiple sessions can be active simultaneously. ",
                "Use get_current_session(external_id='<your-external-id>', source='claude') instead.",
            ))
        );
        assert_eq!(
            page.hint,
            Some("Your external_id is in your transcript path: /path/to/<external_id>.jsonl")
        );
        let page = serde_json::to_value(page)?;
        assert_eq!(page["filters"], serde_json::to_value(filters)?);
        let item = &page["sessions"][0];
        assert_eq!(item["id"], json!(SECOND));
        assert_eq!(item["ref"], json!("reads-a#8"));
        assert_eq!(item["claimed_task_refs"], json!([]));
        let recording: Value = serde_json::from_str(include_str!(
            "../../../tests/contracts/v3/sessions_mcp_list_sessions.json"
        ))?;
        let keys = |row: &Value| {
            row.as_object()
                .expect("brief session projection")
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(
            keys(item),
            keys(&recording["response"]["result"]["sessions"][0])
        );
        Ok(())
    })
}

#[test]
fn list_preserves_filters_and_cursor() -> Result<()> {
    let base = base_seed();
    let seed = format!(
        r"{base}
INSERT INTO sessions (id, external_id, source, project_id, machine_id, status, seq_num, model,
                      created_at, updated_at, last_activity)
SELECT seed.id::uuid, seed.external_id, seed.source, seed.project::uuid, seed.machine::uuid,
       seed.status, seed.seq, seed.model, seed.created::timestamptz,
       seed.updated::timestamptz, seed.activity::timestamptz
FROM (VALUES
    ('{FIRST}', 'low', 'codex', '{PROJECT}', '{MACHINE}', 'active', 7, 'target',
     '2026-11-01T10:00:00Z', '2026-11-01T12:00:00Z', '2026-11-01T15:00:00Z'),
    ('{SECOND}', 'high', 'codex', '{PROJECT}', '{MACHINE}', 'active', 8, 'target',
     '2026-11-01T10:30:00Z', '2026-11-01T12:00:00Z', '2026-11-01T14:00:00Z'),
    ('{FOREIGN}', 'foreign', 'codex', '{OTHER_PROJECT}', '{MACHINE}', 'active', 7, 'target',
     '2026-11-01T10:30:00Z', '2026-11-01T13:00:00Z', '2026-11-01T13:00:00Z'),
    ('a2000000-0000-0000-0000-000000000003', 'away', 'codex', '{PROJECT}', '{AWAY_MACHINE}', 'active', 9, 'target',
     '2026-11-01T10:30:00Z', '2026-11-01T13:00:00Z', '2026-11-01T13:00:00Z'),
    ('a2000000-0000-0000-0000-000000000004', 'source', 'grok', '{PROJECT}', '{MACHINE}', 'active', 10, 'target',
     '2026-11-01T10:30:00Z', '2026-11-01T13:00:00Z', '2026-11-01T13:00:00Z'),
    ('a2000000-0000-0000-0000-000000000005', 'status', 'codex', '{PROJECT}', '{MACHINE}', 'expired', 11, 'target',
     '2026-11-01T10:30:00Z', '2026-11-01T13:00:00Z', '2026-11-01T13:00:00Z'),
    ('a2000000-0000-0000-0000-000000000006', 'model', 'codex', '{PROJECT}', '{MACHINE}', 'active', 12, 'other',
     '2026-11-01T10:30:00Z', '2026-11-01T13:00:00Z', '2026-11-01T13:00:00Z'),
    ('a2000000-0000-0000-0000-000000000007', 'sequence', 'codex', '{PROJECT}', '{MACHINE}', 'active', 6, 'target',
     '2026-11-01T10:30:00Z', '2026-11-01T13:00:00Z', '2026-11-01T13:00:00Z'),
    ('a2000000-0000-0000-0000-000000000008', 'role', 'codex', '{PROJECT}', '{MACHINE}', 'active', 13, 'target',
     '2026-11-01T10:30:00Z', '2026-11-01T13:00:00Z', '2026-11-01T13:00:00Z'),
    ('a2000000-0000-0000-0000-000000000009', 'upper-bound', 'codex', '{PROJECT}', '{MACHINE}', 'active', 14, 'target',
     '2026-11-01T11:00:00Z', '2026-11-01T13:00:00Z', '2026-11-01T13:00:00Z')
) AS seed(id, external_id, source, project, machine, status, seq, model, created, updated, activity);
INSERT INTO tasks (id, project_id, title, seq_num, created_in_session_id)
SELECT id, project_id, external_id, seq_num, id FROM sessions WHERE external_id <> 'role';
"
    );
    with_fixture(&seed, async |pool| {
        let fixture = ListFixture {
            worktrees: BTreeMap::from([
                (SECOND, (WORKTREE, MACHINE)),
                (FIRST, (WORKTREE, AWAY_MACHINE)),
            ]),
            created_tasks: BTreeMap::from([(FIRST, 7), (SECOND, 8)]),
            ..ListFixture::no_blockers()
        };
        let mut filters = HttpListFilters {
            project_id: Some(PROJECT),
            machine_id: Some(MACHINE),
            sources: vec!["codex".into(), "claude".into()],
            statuses: vec!["active".into()],
            models: vec!["target".into()],
            modes: vec!["interactive".into()],
            session_seq_min: Some(7),
            session_seq_max: Some(14),
            task_ref_min: Some(7),
            task_ref_max: Some(14),
            task_ref_roles: vec!["created".into()],
            created_after: Some(timestamp("2026-11-01T10:00:00Z")),
            created_before: Some(timestamp("2026-11-01T11:00:00Z")),
            ..HttpListFilters::default()
        };
        let updated_at = timestamp("2026-11-01T12:00:00Z");
        let scope = ProjectScope::Unconfined;
        let owners = fixture.owners();
        for (id, task, worktree) in [(SECOND, 8, Some(WORKTREE)), (FIRST, 7, None)] {
            let page = list_http_sessions(pool, &filters, 1, scope, MACHINE, &owners).await?;
            assert_eq!(page.count, 1);
            let [row] = &page.sessions[..] else {
                panic!("expected exactly one row")
            };
            assert_eq!(row.session.id, id);
            assert_eq!(row.project_name, Some(Some("reads-a".into())));
            assert_eq!(
                row.session.task_refs.created_task_refs,
                Some(Some(vec![task]))
            );
            assert_eq!(row.worktree_id, Some(worktree));
            assert_eq!(page.next_cursor, Some(SessionCursor { updated_at, id }));
            filters.cursor = page.next_cursor;
        }
        let page = list_http_sessions(pool, &filters, 1, scope, MACHINE, &owners).await?;
        assert!(page.sessions.is_empty());
        assert_eq!(page.next_cursor, None);
        filters.cursor = None;
        filters.task_ref_roles.clear();
        let page = list_http_sessions(pool, &filters, 1, scope, MACHINE, &owners).await?;
        assert!(
            page.sessions.is_empty(),
            "task bounds without roles use claimed links"
        );
        Ok(())
    })
}

#[test]
fn list_preserves_missing_and_terminal_parent_semantics() -> Result<()> {
    let base = base_seed();
    let missing = Uuid::from_u128(0xf2000000_0000_0000_0000_000000000099);
    let seed = format!(
        r"{base}
INSERT INTO sessions (id, external_id, source, project_id, machine_id, status)
SELECT ('a2000000-0000-0000-0000-00000000000' || i)::uuid,
       'ancestry-' || i, 'codex', '{PROJECT}', '{MACHINE}',
       CASE WHEN i >= 6 THEN 'expired' ELSE 'active' END
FROM generate_series(1, 9) AS i;
ALTER TABLE sessions DROP CONSTRAINT sessions_parent_session_id_fkey;
UPDATE sessions AS s SET parent_session_id = links.parent::uuid
FROM (VALUES
    ('ancestry-1', '{missing}'),
    ('ancestry-2', 'a2000000-0000-0000-0000-000000000006'),
    ('ancestry-3', 'a2000000-0000-0000-0000-000000000007'),
    ('ancestry-4', 'a2000000-0000-0000-0000-000000000008'),
    ('ancestry-6', 'a2000000-0000-0000-0000-000000000005'),
    ('ancestry-8', 'a2000000-0000-0000-0000-000000000009'),
    ('ancestry-9', 'a2000000-0000-0000-0000-000000000008')
) AS links(external_id, parent) WHERE s.external_id = links.external_id;
"
    );
    with_fixture(&seed, async |pool| {
        let filters = HttpListFilters {
            project_id: Some(PROJECT),
            status: Some("active".into()),
            ..HttpListFilters::default()
        };
        let fixture = ListFixture::no_blockers();
        let page = list_http_sessions(
            pool,
            &filters,
            10,
            ProjectScope::Unconfined,
            MACHINE,
            &fixture.owners(),
        )
        .await?;
        let parents: BTreeMap<_, _> = page
            .sessions
            .into_iter()
            .map(|s| (s.session.external_id, s.session.parent_session_id))
            .collect();
        assert_eq!(
            parents,
            BTreeMap::from([
                ("ancestry-1".to_owned(), Some(missing)),
                (
                    "ancestry-2".to_owned(),
                    Some(Uuid::from_u128(0xa2000000_0000_0000_0000_000000000005))
                ),
                ("ancestry-3".to_owned(), None),
                ("ancestry-4".to_owned(), None),
                ("ancestry-5".to_owned(), None),
            ])
        );
        let conn = pool.get().await?;
        let unchanged = conn
            .query_one(
                "SELECT parent_session_id FROM sessions WHERE id = $1",
                &[&SECOND],
            )
            .await?;
        assert_eq!(
            unchanged.get::<_, Uuid>(0),
            Uuid::from_u128(0xa2000000_0000_0000_0000_000000000006)
        );
        Ok(())
    })
}

const HOP_CHILD: Uuid = Uuid::from_u128(0xc2000000_0000_0000_0000_000000000001);
const FOREIGN_HOP: Uuid = Uuid::from_u128(0xc2000000_0000_0000_0000_000000000002);
const OWN_LIVE: Uuid = Uuid::from_u128(0xc2000000_0000_0000_0000_000000000003);

/// The listed parents of `PROJECT`'s active sessions under `scope`, over a chain whose
/// child and live ancestor are in `PROJECT` and whose terminal middle hop is in
/// `OTHER_PROJECT`.
fn parents_through_a_foreign_hop(scope: ProjectScope) -> Result<BTreeMap<Uuid, Option<Uuid>>> {
    let base = base_seed();
    let seed = format!(
        r"{base}
INSERT INTO sessions (id, external_id, source, project_id, machine_id, status)
VALUES ('{HOP_CHILD}', 'hop-child', 'codex', '{PROJECT}', '{MACHINE}', 'active'),
       ('{FOREIGN_HOP}', 'hop-foreign', 'codex', '{OTHER_PROJECT}', '{MACHINE}', 'expired'),
       ('{OWN_LIVE}', 'hop-live', 'codex', '{PROJECT}', '{MACHINE}', 'active');
UPDATE sessions SET parent_session_id = '{FOREIGN_HOP}' WHERE id = '{HOP_CHILD}';
UPDATE sessions SET parent_session_id = '{OWN_LIVE}' WHERE id = '{FOREIGN_HOP}';
"
    );
    let mut parents = BTreeMap::new();
    with_fixture(&seed, async |pool| {
        let filters = HttpListFilters {
            project_id: Some(PROJECT),
            status: Some("active".into()),
            ..HttpListFilters::default()
        };
        let fixture = ListFixture::no_blockers();
        let page =
            list_http_sessions(pool, &filters, 10, scope, MACHINE, &fixture.owners()).await?;
        parents.extend(
            page.sessions
                .into_iter()
                .map(|s| (s.session.id, s.session.parent_session_id)),
        );
        Ok(())
    })?;
    Ok(parents)
}

#[test]
fn a_confined_walk_ends_at_a_terminal_hop_in_another_project() -> Result<()> {
    assert_eq!(
        parents_through_a_foreign_hop(ProjectScope::Confined(PROJECT))?,
        BTreeMap::from([(HOP_CHILD, None), (OWN_LIVE, None)]),
        "a confined walk reads no link past another project's terminal session"
    );
    Ok(())
}

#[test]
fn an_unconfined_walk_passes_a_terminal_hop_in_another_project() -> Result<()> {
    assert_eq!(
        parents_through_a_foreign_hop(ProjectScope::Unconfined)?,
        BTreeMap::from([(HOP_CHILD, Some(OWN_LIVE)), (OWN_LIVE, None)]),
        "an unconfined walk passes terminal sessions in any project"
    );
    Ok(())
}

const PIPELINE: Uuid = Uuid::from_u128(0xa2000000_0000_0000_0000_000000000003);
const ACTIVE_CHAT: Uuid = Uuid::from_u128(0xa2000000_0000_0000_0000_000000000004);
const POLICY_MISMATCH: Uuid = Uuid::from_u128(0xa2000000_0000_0000_0000_000000000005);
const ACP: Uuid = Uuid::from_u128(0xa2000000_0000_0000_0000_000000000006);
const TERMINAL: Uuid = Uuid::from_u128(0xa2000000_0000_0000_0000_000000000007);

fn resumability_seed() -> String {
    let base = base_seed();
    format!(
        r"{base}
INSERT INTO sessions (id, external_id, source, project_id, machine_id, status, session_type, updated_at)
SELECT ('a2000000-0000-0000-0000-00000000000' || i)::uuid,
       'resumability-' || i, 'codex', '{PROJECT}', '{MACHINE}', 'active',
       CASE WHEN i IN (4, 5, 6) THEN 'web_chat' ELSE 'terminal' END,
       timestamptz '2026-11-01T12:00:00Z' - make_interval(mins => i)
FROM generate_series(1, 7) AS i;"
    )
}

#[test]
fn resumability_exact_page_and_cursor() -> Result<()> {
    with_fixture(&resumability_seed(), async |pool| {
        let fixture = ListFixture {
            active_runs: Some(vec![SECOND]),
            active_pipelines: Some(vec![PIPELINE]),
            web_chat: BTreeMap::from([
                (ACTIVE_CHAT, (true, true)),
                (POLICY_MISMATCH, (false, false)),
                (ACP, (false, true)),
            ]),
            acp: Some(ACP),
            ..ListFixture::default()
        };
        let owners = fixture.owners();
        let mut filters = HttpListFilters {
            project_id: Some(PROJECT),
            current_session_id: Some(FIRST),
            include_resumability: true,
            ..HttpListFilters::default()
        };
        let scope = ProjectScope::Unconfined;
        let first = list_http_sessions(pool, &filters, 1, scope, MACHINE, &owners).await?;
        let [row] = &first.sessions[..] else {
            panic!("expected one eligible ACP session")
        };
        assert_eq!(row.session.id, ACP);
        assert_eq!(row.is_resumable, Some(true));
        assert_eq!(row.resume_blocked_reason, Some(None));
        assert_eq!(
            serde_json::to_value(&row.acp)?,
            json!({"provider":"synthetic-acp"})
        );
        assert_eq!(
            first.next_cursor,
            Some(SessionCursor {
                updated_at: timestamp("2026-11-01T11:54:00Z"),
                id: ACP
            })
        );
        filters.cursor = first.next_cursor;
        let second = list_http_sessions(pool, &filters, 1, scope, MACHINE, &owners).await?;
        let [row] = &second.sessions[..] else {
            panic!("expected one eligible terminal session")
        };
        assert_eq!(row.session.id, TERMINAL);
        assert_eq!(row.is_resumable, Some(true));
        assert!(row.acp.is_none());
        assert_eq!(second.next_cursor, None);
        Ok(())
    })
}

#[test]
fn resumability_owner_fault_is_internal_error() -> Result<()> {
    with_fixture(&resumability_seed(), async |pool| {
        let filters = HttpListFilters {
            project_id: Some(PROJECT),
            include_resumability: true,
            ..HttpListFilters::default()
        };
        for fixture in [
            ListFixture {
                active_runs: None,
                ..ListFixture::no_blockers()
            },
            ListFixture {
                active_pipelines: None,
                ..ListFixture::no_blockers()
            },
        ] {
            let error = list_http_sessions(
                pool,
                &filters,
                1,
                ProjectScope::Unconfined,
                MACHINE,
                &fixture.owners(),
            )
            .await
            .expect_err("owner query failure should surface");
            assert_eq!(error.class(), DomainErrorClass::Internal);
            assert_eq!(error.message(), "Internal server error");
        }
        Ok(())
    })
}

struct DetailFixture {
    tasks: ListFixture,
    memory: Option<i64>,
    skills: Option<i64>,
    commits: Option<i64>,
    stored: Map<String, Value>,
    defaults: Map<String, Value>,
}

impl Default for DetailFixture {
    fn default() -> Self {
        Self {
            tasks: ListFixture {
                closed_tasks: Some(2),
                ..ListFixture::no_blockers()
            },
            memory: Some(3),
            skills: Some(2),
            commits: Some(2),
            stored: Map::new(),
            defaults: Map::new(),
        }
    }
}

impl MemoryRead for DetailFixture {
    fn memories_created(&self, session: Uuid, _: ProjectScope) -> OwnerRead<'_, i64> {
        Box::pin(async move {
            assert_eq!(session, FIRST);
            self.memory.ok_or_else(internal_fault)
        })
    }
}

impl SkillsRead for DetailFixture {
    fn skills_used(&self, session: Uuid, _: ProjectScope) -> OwnerRead<'_, i64> {
        Box::pin(async move {
            assert_eq!(session, FIRST);
            self.skills.ok_or_else(internal_fault)
        })
    }
}

impl CommitCountRead for DetailFixture {
    fn commit_count<'a>(&'a self, session: &'a SessionRow, _: ProjectScope) -> OwnerRead<'a, i64> {
        Box::pin(async move {
            assert_eq!(session.id, FIRST);
            self.commits.ok_or_else(internal_fault)
        })
    }
}

impl SessionVariablesRead for DetailFixture {
    fn stored_variables(&self, session: Uuid) -> OwnerRead<'_, Map<String, Value>> {
        Box::pin(async move {
            assert_eq!(session, FIRST);
            Ok(self.stored.clone())
        })
    }
}

impl VariableDefaultsRead for DetailFixture {
    fn defaults<'a>(&'a self, session: &'a SessionRow) -> OwnerRead<'a, Map<String, Value>> {
        Box::pin(async move {
            assert_eq!(session.id, FIRST);
            Ok(self.defaults.clone())
        })
    }
}

async fn detail(
    pool: &Pool,
    fixture: &DetailFixture,
    overrides: ContextOverrides<'_>,
) -> Result<HttpSession> {
    let owners = DetailOwners {
        tasks: &fixture.tasks,
        memory: fixture,
        skills: fixture,
        commits: fixture,
        variable_defaults: fixture,
        variables: fixture,
    };
    Ok(
        session_detail(pool, FIRST, ProjectScope::Unconfined, overrides, &owners)
            .await?
            .expect("seeded session detail"),
    )
}

#[test]
fn detail_context_window_matches_precedence() -> Result<()> {
    let base = three_session_seed();
    let seed = format!(
        r"{base}
UPDATE sessions SET model = 'context-fixture', context_window = 80000, context_usage_confidence = 'reported'
WHERE id = '{FIRST}';
INSERT INTO token_events (session_id, project_id, source, origin, event_at, context_window) VALUES
    ('{FIRST}', '{PROJECT}', 'codex', 'transcript', now(), NULL),
    ('{FIRST}', '{PROJECT}', 'codex', 'transcript', now() - interval '1 minute', 72000),
    ('{FIRST}', '{PROJECT}', 'codex', 'transcript', now() - interval '2 minutes', 64000);
"
    );
    with_fixture(&seed, async |pool| {
        let mut fixture = DetailFixture::default();
        fixture
            .stored
            .insert("context_window".into(), json!(62_000));
        fixture
            .stored
            .insert("model_context_window".into(), json!(60_000));
        fixture
            .defaults
            .insert("context_window".into(), json!(61_000));
        // The configured order puts the specific key first; sorted keys would not.
        let server = [
            ("context-fixture".to_owned(), 96_000),
            ("context".to_owned(), 40_000),
        ];
        let services = [("context-fixture".to_owned(), 98_000)];
        let both = || ContextOverrides {
            server: Some(&server),
            services: Some(&services),
        };
        let found = detail(pool, &fixture, both()).await?;
        assert_eq!(
            found.session.context_window,
            Some(62_000),
            "stored values override definition defaults"
        );
        fixture.stored.clear();
        let found = detail(pool, &fixture, both()).await?;
        assert_eq!(
            found.session.context_window,
            Some(61_000),
            "installed defaults precede events"
        );
        fixture.defaults.clear();
        let found = detail(pool, &fixture, both()).await?;
        assert_eq!(
            found.session.context_window,
            Some(72_000),
            "latest positive event wins"
        );
        pool.get()
            .await?
            .execute("DELETE FROM token_events WHERE session_id = $1", &[&FIRST])
            .await?;
        let found = detail(pool, &fixture, both()).await?;
        assert_eq!(
            found.session.context_window,
            Some(80_000),
            "reported stored value wins"
        );
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET context_usage_confidence = 'estimated' WHERE id = $1",
                &[&FIRST],
            )
            .await?;
        let found = detail(pool, &fixture, both()).await?;
        assert_eq!(
            found.session.context_window,
            Some(96_000),
            "server override wins over services config"
        );
        let found = detail(
            pool,
            &fixture,
            ContextOverrides {
                server: None,
                services: Some(&services),
            },
        )
        .await?;
        assert_eq!(
            found.session.context_window,
            Some(98_000),
            "services config is the fallback"
        );
        Ok(())
    })
}

#[test]
fn detail_context_window_matches_local_observation() -> Result<()> {
    let base = three_session_seed();
    let seed = format!(
        r"{base}
UPDATE sessions SET is_local = true, model = 'endpoint:metal/resolved-model', context_window = 48000,
                    context_usage_confidence = 'reported' WHERE id = '{FIRST}';
"
    );
    with_fixture(&seed, async |pool| {
        let mut fixture = DetailFixture::default();
        let route = json!({
            "machine_id": MACHINE, "endpoint_id": "endpoint:metal",
            "configuration_fingerprint": "synthetic-endpoint-config", "provider": "endpoint:metal",
            "protocol": "vllm", "model_id": "resolved-model", "instance_id": null,
            "api_base": "http://127.0.0.1:8000/v1", "is_local": true,
        });
        let observation = json!({
            "machine_id": MACHINE, "endpoint_id": "endpoint:metal",
            "configuration_fingerprint": "synthetic-endpoint-config", "provider": "endpoint:metal",
            "model_id": "resolved-model", "instance_id": null, "digest": null,
            "canonical_limit": null, "runtime_limit": 32_768, "effective_limit": 32_768,
            "observed_at": "2026-11-01T12:00:00+00:00", "provenance": {"runtime_limit": "test:runtime"},
            "diagnostics": [], "instances": [{
                "model_id": "resolved-model", "instance_id": null, "digest": null,
                "canonical_limit": null, "runtime_limit": 32_768,
                "provenance": {"runtime_limit": "test:runtime"}, "diagnostics": [],
            }],
        });
        fixture.stored.insert("_local_context_route".into(), route);
        fixture
            .stored
            .insert("_local_context_observation".into(), observation.clone());
        let found = detail(pool, &fixture, ContextOverrides::default()).await?;
        assert_eq!(found.session.context_window, Some(32_768));
        fixture
            .stored
            .insert("context_window".into(), json!(28_000));
        let found = detail(pool, &fixture, ContextOverrides::default()).await?;
        assert_eq!(found.session.context_window, Some(28_000));
        let server = [("resolved-model".to_owned(), 26_000)];
        let override_only = || ContextOverrides {
            server: Some(&server),
            services: None,
        };
        let found = detail(pool, &fixture, override_only()).await?;
        assert_eq!(found.session.context_window, Some(26_000));
        fixture.stored.remove("_local_context_observation");
        let found = detail(pool, &fixture, override_only()).await?;
        assert_eq!(
            found.session.context_window, None,
            "an override cannot establish local evidence"
        );
        let mut mismatch = observation;
        mismatch["machine_id"] = json!(AWAY_MACHINE);
        fixture
            .stored
            .insert("_local_context_observation".into(), mismatch);
        let found = detail(pool, &fixture, override_only()).await?;
        assert_eq!(
            found.session.context_window, None,
            "the observation must match the session route"
        );
        Ok(())
    })
}

#[test]
fn detail_tasks_closed_uses_gtasks() -> Result<()> {
    with_fixture(&three_session_seed(), async |pool| {
        let found = detail(pool, &DetailFixture::default(), ContextOverrides::default()).await?;
        assert_eq!(serde_json::to_value(found)?["tasks_closed"], json!(2));
        Ok(())
    })
}

#[test]
fn detail_memories_created_uses_memory_port() -> Result<()> {
    with_fixture(&three_session_seed(), async |pool| {
        let found = detail(pool, &DetailFixture::default(), ContextOverrides::default()).await?;
        assert_eq!(serde_json::to_value(found)?["memories_created"], json!(3));
        Ok(())
    })
}

#[test]
fn detail_skills_used_uses_skills_port() -> Result<()> {
    with_fixture(&three_session_seed(), async |pool| {
        let found = detail(pool, &DetailFixture::default(), ContextOverrides::default()).await?;
        assert_eq!(serde_json::to_value(found)?["skills_used"], json!(2));
        Ok(())
    })
}

#[test]
fn detail_stats_faults_fall_back_to_zero_independently() -> Result<()> {
    with_fixture(&three_session_seed(), async |pool| {
        for missing in [
            "tasks_closed",
            "memories_created",
            "skills_used",
            "commit_count",
        ] {
            let mut fixture = DetailFixture::default();
            match missing {
                "tasks_closed" => fixture.tasks.closed_tasks = None,
                "memories_created" => fixture.memory = None,
                "skills_used" => fixture.skills = None,
                "commit_count" => fixture.commits = None,
                _ => unreachable!(),
            }
            let found = detail(pool, &fixture, ContextOverrides::default()).await?;
            let json = serde_json::to_value(found)?;
            for (key, count) in [
                ("tasks_closed", 2),
                ("memories_created", 3),
                ("skills_used", 2),
                ("commit_count", 2),
            ] {
                assert_eq!(
                    json[key],
                    json!(if key == missing { 0 } else { count }),
                    "{key} when {missing} fails"
                );
            }
        }
        Ok(())
    })
}
