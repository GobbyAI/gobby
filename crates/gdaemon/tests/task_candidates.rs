//! The dormant native Tasks candidate assembly (#27002, RED 5238).
//!
//! The listing follows Python's recorded `gobby-tasks` listing
//! (`tasks_mcp_list_tools_gobby_tasks`). Before the daemon binds the seams, the candidates give
//! exactly the answers of an unbound candidate. Once bound, `claim_task` marks the session
//! active, `create_task` reads the live `gobby-tasks.show_result_on_create`, and an escalation
//! publishes its `task_progress` frame. The checkout probe is built with the candidates.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::DateTime;
use gobby_agents::messaging::mailbox::{read_pending, store_without_wake_fenced};
use gobby_core::family::{
    ConfigEpoch, ConfigEpochPublisher, ContextParts, DegradedServices, Extensions, FamilyContext,
    FramePublisher, PublishRefused, config_channel,
};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::mcp::task_close_candidate;
use gobby_daemon::task_candidates::{
    TaskCandidateSeams, bind_task_candidates, task_write_fragments,
};
use gobby_sessions::register::{Registration, register_session_in};
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use gobby_tasks::mcp::{compose, read_fragments};
use gobby_test_support::database::RunDatabase;
use serde_json::{Map, Value, json};
use uuid::Uuid;

#[cfg(unix)]
#[path = "task_candidates/close_gateway.rs"]
mod close_gateway;
#[path = "task_candidates/landing_messages.rs"]
mod landing_messages;

const TASKS: &str = "gobby-tasks";
const PROJECT: &str = "10000000-0000-4000-8000-000000027002";
const MACHINE: &str = "20000000-0000-4000-8000-000000027002";
/// Sessions of [`PROJECT`]: an active caller, a paused one, the holder of [`HELD`], a claim
/// coordinator and the parent of [`ESCALATED`]'s live agent run, which holds no claim.
const CALLER: &str = "30000000-0000-4000-8000-000000027001";
const PAUSED: &str = "30000000-0000-4000-8000-000000027002";
const HOLDER: &str = "30000000-0000-4000-8000-000000027003";
const COORDINATOR: &str = "30000000-0000-4000-8000-000000027004";
const PARENT: &str = "30000000-0000-4000-8000-000000027005";
/// Open tasks: `#1` held by [`HOLDER`], `#2` held by [`CALLER`], `#3` unclaimed.
const HELD: &str = "40000000-0000-4000-8000-000000027001";
const ESCALATED: &str = "40000000-0000-4000-8000-000000027002";
const UNCLAIMED: &str = "40000000-0000-4000-8000-000000027003";
const FENCE: &str = "task-candidates-test";
const SHOW_RESULT: &str = "gobby-tasks.show_result_on_create";
const INACTIVE_CLAIM: &str = "claim=true ignored: current session could not be marked active";
/// How long a bound seam may take to see a published configuration epoch.
const OBSERVED_WITHIN: Duration = Duration::from_secs(10);

/// The `gobby-tasks` tools the assembly and the read fragments serve, written out apart from
/// the code that registers them, so a tool the assembly drops fails the listing.
const EXPECTED: [&str; 23] = [
    "create_task",
    "delete_task",
    "add_dependency",
    "remove_dependency",
    "claim_task",
    "link_task_to_session",
    "reopen_task",
    "escalate_task",
    "de_escalate_task",
    "release_task_claim",
    "hand_off_task_claim",
    "delegate_task",
    "get_task",
    "list_tasks",
    "get_session_tasks",
    "get_task_sessions",
    "search_tasks",
    "get_dependency_tree",
    "check_dependency_cycles",
    "list_ready_tasks",
    "list_blocked_tasks",
    "suggest_next_task",
    "get_task_diff",
];

/// Records every frame published through it.
#[derive(Default)]
struct RecordingPublisher {
    filters: Mutex<Vec<Value>>,
}

impl RecordingPublisher {
    fn filters(&self) -> Vec<Value> {
        self.filters.lock().expect("recorded frames").clone()
    }
}

impl FramePublisher for RecordingPublisher {
    fn publish_frames(&self, filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        self.filters
            .lock()
            .expect("recorded frames")
            .push(filter.clone());
        Ok(())
    }
}

/// An epoch whose active values hold only `gobby-tasks.show_result_on_create`.
fn epoch(revision: i64, show: bool) -> ConfigEpoch {
    ConfigEpoch {
        revision,
        active_values: Arc::new(Map::from_iter([(SHOW_RESULT.to_owned(), json!(show))])),
    }
}

/// The assembly with the read fragments, as the production composer lists them, and the bag
/// it shared its seams through.
fn assembled(pool: &Arc<Pool>) -> Result<(ToolRegistry, Extensions)> {
    let mut services = Extensions::new();
    let mut fragments =
        task_write_fragments(Arc::clone(pool), Uuid::parse_str(MACHINE)?, &mut services);
    fragments.extend(read_fragments(Arc::clone(pool)));
    Ok((ToolRegistry::new(compose(fragments))?, services))
}

/// A start context over `services`, the serve pool, `publisher` and a configuration channel
/// seeded with `initial`.
fn context(
    services: Extensions,
    pool: Option<Arc<Pool>>,
    publisher: Arc<RecordingPublisher>,
    initial: ConfigEpoch,
) -> (FamilyContext, Arc<ConfigEpochPublisher>) {
    let (config_publisher, config) = config_channel(initial);
    let context = FamilyContext::new(ContextParts {
        publisher,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: pool,
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher: Arc::clone(&config_publisher),
        startup: None,
        extensions: services,
    });
    (context, config_publisher)
}

fn as_session(session: &str) -> ToolContext {
    ToolContext {
        session_id: Some(session.to_owned()),
        project_id: Some(PROJECT.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: session.to_owned(),
            project_id: PROJECT.to_owned(),
            user_id: None,
        }),
        ..Default::default()
    }
}

async fn call(registry: &ToolRegistry, tool: &str, session: &str, arguments: Value) -> Value {
    match registry
        .call(TASKS, tool, as_session(session), arguments)
        .await
    {
        Ok(answer) => answer,
        Err(error) => json!({"raised": error.to_string()}),
    }
}

#[tokio::test]
async fn compact_candidate_times_keep_project_scope_and_earliest_event() -> Result<()> {
    let hub = Hub::open().await?;
    let (registry, _) = assembled(&hub.pool)?;
    let project = Uuid::new_v4();
    let client = hub.pool.get().await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'other-candidate-project')",
            &[&project],
        )
        .await?;
    drop(client);
    let registration = Registration {
        external_id: "other-candidate-sender",
        source: "codex",
        machine_id: MACHINE.parse()?,
        project_id: project,
        transcript_path: None,
        git_branch: None,
        parent_session_id: None,
        agent_run_id: None,
        agent_depth: 0,
        sandbox_enabled: None,
        sandbox_policy_hash: None,
    };
    let foreign = hub
        .pool
        .fenced_transaction(None, async |tx| -> Result<_> {
            Ok(register_session_in(tx, &registration).await?)
        })
        .await?;
    assert_eq!(foreign.project_id, project);
    let foreign_context = ToolContext {
        session_id: Some(foreign.id.to_string()),
        project_id: Some(project.to_string()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: foreign.id.to_string(),
            project_id: project.to_string(),
            user_id: None,
        }),
        ..Default::default()
    };
    let other = registry
        .call(
            TASKS,
            "create_task",
            foreign_context.clone(),
            json!({"title": "task in other project", "category": "code"}),
        )
        .await?;
    assert_eq!(other["ref"], "#1", "{other}");

    let from = CALLER.parse()?;
    let to = HOLDER.parse()?;
    let foreign_event = "EVENT=CANDIDATE TASK=#1 foreign";
    let first = "Event received:\nEVENT=CANDIDATE TASK=#1 earliest";
    let later = "EVENT=CANDIDATE TASK=#1 later";
    let second = "EVENT=CANDIDATE TASK=#2";
    let invalid = "EVENT=CANDIDATE TASK=#3.invalid";
    for (sender, content) in [
        (foreign.id, foreign_event),
        (from, first),
        (from, later),
        (from, second),
        (from, invalid),
    ] {
        store_without_wake_fenced(&hub.pool, sender, to, content).await?;
    }
    let inbox = read_pending(&hub.pool, to).await?;
    let sent_at = |content: &str| {
        inbox
            .iter()
            .find(|message| message.content == content)
            .map(|message| message.sent_at)
            .with_context(|| format!("missing fixture message: {content}"))
    };
    assert!(sent_at(foreign_event)? < sent_at(first)?);
    assert!(sent_at(first)? < sent_at(later)?);

    let page = call(
        &registry,
        "list_tasks",
        CALLER,
        json!({"closed": false, "view": "compact", "limit": 2}),
    )
    .await;
    assert_eq!(page["count"], 2, "{page}");
    assert_eq!(page["total"], 3);
    assert_eq!(page["next_offset"], 2);
    assert_eq!(page["columns"][10], "candidate_sent_at");
    for (index, reference, content) in [(0usize, "#1", first), (1, "#2", second)] {
        let row = &page["rows"][index];
        assert_eq!(row[0], reference);
        let actual = row[10].as_str().context("candidate timestamp")?;
        assert_eq!(DateTime::parse_from_rfc3339(actual)?, sent_at(content)?);
    }

    let tail = call(
        &registry,
        "list_tasks",
        CALLER,
        json!({"closed": false, "view": "compact", "limit": 2, "offset": 2}),
    )
    .await;
    assert_eq!(tail["count"], 1, "{tail}");
    assert_eq!(tail["next_offset"], Value::Null);
    assert_eq!(tail["rows"][0][0], "#3");
    assert_eq!(tail["rows"][0][10], Value::Null);

    let other_card = registry
        .call(
            TASKS,
            "get_task",
            foreign_context,
            json!({"task_id": "#1", "brief": false}),
        )
        .await?;
    let actual = other_card["candidate_sent_at"]
        .as_str()
        .context("foreign candidate timestamp")?;
    assert_eq!(
        DateTime::parse_from_rfc3339(actual)?,
        sent_at(foreign_event)?
    );
    Ok(())
}

/// One isolated hub seeded with [`PROJECT`], its sessions and tasks, and a fenced pool.
struct Hub {
    _database: RunDatabase,
    pool: Arc<Pool>,
}

impl Hub {
    async fn open() -> Result<Self> {
        tokio::task::spawn_blocking(Self::prepare).await?
    }

    fn prepare() -> Result<Self> {
        let database =
            crate::fixture_database::ready_database().context("isolated task candidates hub")?;
        let mut db = connect_readwrite_without_grant(database.url())?;
        db.batch_execute(&format!(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('{FENCE}', 1, 'fixture');
             WITH owner AS (
                INSERT INTO users (id, email, name, password_hash)
                VALUES (gen_random_uuid(), 'candidates@example.invalid', 'candidates', 'unused')
                RETURNING id
             )
             INSERT INTO machines (id, owner_user_id) SELECT '{MACHINE}', id FROM owner;
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'task-candidates');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num,
                                   session_type, status, transcript_processed, updated_at,
                                   last_activity)
             SELECT id::uuid, id, '{MACHINE}', 'test', '{PROJECT}', seq, 'terminal', status,
                    TRUE, now() - interval '1 hour', now() - interval '1 hour'
             FROM (VALUES ('{CALLER}', 1, 'active'), ('{PAUSED}', 2, 'paused'),
                          ('{HOLDER}', 3, 'active'), ('{COORDINATOR}', 4, 'active'),
                          ('{PARENT}', 5, 'active')) s(id, seq, status);
             INSERT INTO tasks (id, project_id, title, seq_num, path_cache, claimed_by_session_id)
             VALUES ('{HELD}', '{PROJECT}', 'held', 1, '1', '{HOLDER}'),
                    ('{ESCALATED}', '{PROJECT}', 'escalated', 2, '2', '{CALLER}'),
                    ('{UNCLAIMED}', '{PROJECT}', 'unclaimed', 3, '3', NULL);
             INSERT INTO session_tasks (session_id, task_id, action)
             VALUES ('{HOLDER}', '{HELD}', 'claimed'), ('{CALLER}', '{ESCALATED}', 'claimed');
             INSERT INTO session_variables (session_id, variables)
             VALUES ('{HOLDER}', '{{\"claimed_tasks\": {{\"{HELD}\": \"#1\"}}}}'),
                    ('{CALLER}', '{{\"claimed_tasks\": {{\"{ESCALATED}\": \"#2\"}}}}'),
                    ('{COORDINATOR}', '{{\"_agent_type\": \"candidate-claims-fixture\"}}');
             INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
             VALUES (gen_random_uuid(), '{PROJECT}', 'candidate-claims-fixture',
                     '{{\"name\": \"candidate-claims-fixture\",
                        \"capabilities\": [\"manage_task_claims\"],
                        \"prompts\": {{\"agent\": \"candidate fixture\"}},
                        \"workflows\": {{\"rule_selectors\": {{}}}}}}', true);
             INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt,
                                     task_id)
             VALUES (gen_random_uuid(), '{MACHINE}', '{PARENT}', 'codex', 'running', 'fixture',
                     '{ESCALATED}')"
        ))?;
        drop(db);
        let pool = Arc::new(
            Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 3,
                    application_name: "gobby-gdaemon-task-candidates-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(FENCE, 1)),
        );
        Ok(Self {
            _database: database,
            pool,
        })
    }

    async fn status(&self, session: &str) -> Result<String> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT status FROM sessions WHERE id = $1::text::uuid",
                &[&session],
            )
            .await?
            .try_get(0)?)
    }

    async fn holder(&self, task: &str) -> Result<Option<String>> {
        Ok(self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&task],
            )
            .await?
            .try_get(0)?)
    }
}

/// The keys of an answer, in its order.
fn keys(answer: &Value) -> Vec<&str> {
    answer
        .as_object()
        .map(|answer| answer.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

/// Python's recorded listing filtered to [`EXPECTED`], in its order: the assembly replaces the
/// waiting `create_task` with the candidate's and lists every candidate tool where Python does.
#[test]
fn the_assembly_lists_its_tools_where_python_does() -> Result<()> {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/tasks_mcp_list_tools_gobby_tasks.json"
    ))?;
    let recorded: Vec<&str> = recording["response"]["result"]["structuredContent"]["tools"]
        .as_array()
        .context("recorded tools")?
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .filter(|name| EXPECTED.contains(name))
        .collect();
    assert_eq!(
        recorded.len(),
        EXPECTED.len(),
        "every expected tool is recorded"
    );

    let (registry, services) = assembled(&unconnected_pool()?)?;
    let listed: Vec<&str> = registry.tools(TASKS).map(|tool| tool.name()).collect();
    assert_eq!(listed, recorded);
    assert!(
        services.get::<TaskCandidateSeams>().is_some(),
        "seams shared"
    );
    Ok(())
}

struct UnavailableClosePolicy;

impl ClosureEvaluator for UnavailableClosePolicy {
    fn evaluate<'a>(
        &'a self,
        _snapshot: &'a ClosureSnapshot,
        _agent: &'a Value,
        _rules: &'a [Value],
    ) -> BoxFut<'a, Result<ClosureDecision, ClosureEvaluationError>> {
        Box::pin(async { Err(ClosureEvaluationError::TimedOut) })
    }
}

#[test]
fn close_candidates_list_kept_tools_in_recorded_order() -> Result<()> {
    let kept = [
        "close_task",
        "repair_closed_candidate",
        "link_commit",
        "unlink_commit",
        "auto_link_commits",
        "get_task_diff",
        "record_attestation",
        "list_attestations",
    ];
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/tasks_mcp_list_tools_gobby_tasks.json"
    ))?;
    let recorded: Vec<&str> = recording["response"]["result"]["structuredContent"]["tools"]
        .as_array()
        .context("recorded Tasks descriptors")?
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .filter(|name| kept.contains(name))
        .collect();
    let pool = unconnected_pool()?;
    let mut fragments = task_close_candidate::fragments(
        Arc::clone(&pool),
        Uuid::parse_str(MACHINE)?,
        Arc::new(UnavailableClosePolicy),
        None,
    );
    fragments.extend(read_fragments(pool));
    let registry = ToolRegistry::new(compose(fragments))?;
    let listed: Vec<&str> = registry.tools(TASKS).map(|tool| tool.name()).collect();
    for retired in [
        "record_closing_step",
        "record_implementation_step",
        "record_review_step",
        "record_test_step",
    ] {
        assert!(!listed.contains(&retired), "retired descriptor: {retired}");
    }
    assert_eq!(recorded, kept, "expected kept descriptors from recording");
    assert_eq!(
        listed
            .into_iter()
            .filter(|name| kept.contains(name))
            .collect::<Vec<_>>(),
        recorded,
        "complete dormant close and commit descriptor listing",
    );
    Ok(())
}

/// Before the bind, and on a context whose bag holds no seams, the candidates answer as unbound
/// candidates: no session can be marked active and no frame reaches a subscriber.
#[tokio::test]
async fn unbound_seams_give_the_unbound_answers() -> Result<()> {
    let hub = Hub::open().await?;
    let (registry, services) = assembled(&hub.pool)?;
    let publisher = Arc::new(RecordingPublisher::default());
    let (_context, _config) = context(
        services,
        Some(Arc::clone(&hub.pool)),
        Arc::clone(&publisher),
        epoch(1, true),
    );
    // A context without the seams binds nothing and leaves these candidates unbound.
    bind_task_candidates(&FamilyContext::unconfigured());

    let refused = call(&registry, "claim_task", PARENT, json!({"task_id": "#3"})).await;
    assert_eq!(refused["error_code"], "SESSION_INACTIVE", "{refused}");
    assert_eq!(hub.holder(UNCLAIMED).await?, None);

    let created = call(
        &registry,
        "create_task",
        PAUSED,
        json!({"title": "unbound create", "category": "code", "claim": true}),
    )
    .await;
    assert_eq!(
        keys(&created),
        ["id", "seq_num", "ref", "warning"],
        "{created}"
    );
    assert_eq!(created["warning"], INACTIVE_CLAIM);
    let id = created["id"].as_str().context("created id")?;
    assert_eq!(hub.holder(id).await?, None);
    assert_eq!(hub.status(PAUSED).await?, "paused");

    let escalated = call(
        &registry,
        "escalate_task",
        CALLER,
        json!({"task_id": "#2", "reason": "unbound"}),
    )
    .await;
    assert_eq!(escalated, json!({}));
    assert_eq!(publisher.filters(), Vec::<Value>::new());
    Ok(())
}

/// The bind marks a claiming session active, forwards the start context's configuration (the
/// epoch already published at the bind, then each later one) and publishes progress frames.
#[tokio::test]
async fn bound_seams_reach_the_daemon() -> Result<()> {
    let hub = Hub::open().await?;
    let (registry, services) = assembled(&hub.pool)?;
    let publisher = Arc::new(RecordingPublisher::default());
    let (context, config) = context(
        services,
        Some(Arc::clone(&hub.pool)),
        Arc::clone(&publisher),
        epoch(1, true),
    );
    let seams = context
        .extension::<TaskCandidateSeams>()
        .context("seams in the bag")?;
    let mut observed = seams.subscribe_config();
    bind_task_candidates(&context);

    // The epoch published before the bind reaches the candidates.
    tokio::time::timeout(
        OBSERVED_WITHIN,
        observed.wait_for(|seen| seen.revision == 1),
    )
    .await
    .context("the published epoch was not forwarded")??;
    let created = call(
        &registry,
        "create_task",
        PAUSED,
        json!({"title": "bound create", "category": "code", "claim": true}),
    )
    .await;
    assert_eq!(created["title"], "bound create", "{created}");
    assert!(created.get("warning").is_none(), "{created}");
    let id = created["id"].as_str().context("created id")?;
    assert_eq!(hub.holder(id).await?, Some(PAUSED.to_owned()));
    assert_eq!(hub.status(PAUSED).await?, "active");

    // A later epoch reaches the candidates through the start context's one publisher.
    config
        .reload(|| async { Ok::<_, std::convert::Infallible>(epoch(2, false)) })
        .await?;
    tokio::time::timeout(
        OBSERVED_WITHIN,
        observed.wait_for(|seen| seen.revision == 2),
    )
    .await
    .context("the reloaded epoch was not forwarded")??;
    let created = call(
        &registry,
        "create_task",
        CALLER,
        json!({"title": "ids only", "category": "code"}),
    )
    .await;
    assert_eq!(keys(&created), ["id", "seq_num", "ref"], "{created}");

    let claimed = call(&registry, "claim_task", PARENT, json!({"task_id": "#3"})).await;
    assert!(claimed.get("error_code").is_none(), "{claimed}");
    assert_eq!(hub.holder(UNCLAIMED).await?, Some(PARENT.to_owned()));

    let escalated = call(
        &registry,
        "escalate_task",
        CALLER,
        json!({"task_id": "#2", "reason": "bound"}),
    )
    .await;
    assert_eq!(escalated, json!({}));
    let frames = publisher.filters();
    // The activity's status changes reach subscribers through the start context too.
    let updated: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["event"] == "session_updated")
        .map(|frame| &frame["session_id"])
        .collect();
    assert_eq!(updated, [PAUSED, PARENT], "{frames:?}");
    let progress: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["event"] == "task_progress")
        .collect();
    assert_eq!(progress.len(), 1, "{frames:?}");
    assert_eq!(progress[0]["task_id"], ESCALATED);
    assert_eq!(progress[0]["parent_session_id"], PARENT);
    Ok(())
}

/// A pool that never connects, for the cases that make no call.
fn unconnected_pool() -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-task-candidates-unconnected".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?))
}

/// Waits until the runtime holds at most `alive` tasks, within [`OBSERVED_WITHIN`].
async fn settles_to(alive: usize) -> bool {
    let metrics = tokio::runtime::Handle::current().metrics();
    tokio::time::timeout(OBSERVED_WITHIN, async {
        while metrics.num_alive_tasks() > alive {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

/// The forwarding the bind starts ends when either side closes: the start context's
/// configuration, or every candidate that reads the forwarded epoch.
#[tokio::test(flavor = "current_thread")]
async fn forwarding_ends_when_either_side_closes() -> Result<()> {
    let baseline = tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks();
    for closing in ["context", "candidates"] {
        let pool = unconnected_pool()?;
        let (registry, services) = assembled(&pool)?;
        let (context, config) = context(
            services,
            None,
            Arc::new(RecordingPublisher::default()),
            epoch(1, false),
        );
        let seams = context
            .extension::<TaskCandidateSeams>()
            .context("seams in the bag")?;
        let mut observed = seams.subscribe_config();
        bind_task_candidates(&context);
        tokio::time::timeout(
            OBSERVED_WITHIN,
            observed.wait_for(|seen| seen.revision == 1),
        )
        .await
        .with_context(|| format!("{closing}: the published epoch was not forwarded"))??;
        drop(observed);
        match closing {
            "context" => {
                drop((context, config));
                assert!(
                    settles_to(baseline).await,
                    "{closing}: forwarding still runs"
                );
                drop((registry, seams));
            }
            _ => {
                drop((registry, seams));
                assert!(
                    settles_to(baseline).await,
                    "{closing}: forwarding still runs"
                );
                drop((context, config));
            }
        }
    }
    Ok(())
}

/// Git for the fixture repository, with no user or system configuration.
fn git(directory: &Path, args: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .current_dir(directory)
        .args(args)
        .env_clear()
        .envs([
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_AUTHOR_NAME", "Synthetic Checkout"),
            ("GIT_AUTHOR_EMAIL", "checkout@example.test"),
            ("GIT_COMMITTER_NAME", "Synthetic Checkout"),
            ("GIT_COMMITTER_EMAIL", "checkout@example.test"),
        ])
        .envs(std::env::var("PATH").map(|path| ("PATH", path)))
        .output()?;
    ensure!(
        output.status.success(),
        "fixture git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// The Git checkout probe is built with the candidates, before anything is bound, over this
/// machine's registrations: the holder's file recorded without a root is read in the project's
/// checkout on [`MACHINE`]. Its uncommitted change refuses a coordinator's release, and once
/// committed the release goes through.
#[tokio::test]
async fn the_checkout_probe_is_built_with_the_candidates() -> Result<()> {
    let hub = Hub::open().await?;
    let temp = tempfile::tempdir()?;
    let checkout = temp.path().canonicalize()?;
    git(&checkout, &["init", "--initial-branch=main"])?;
    std::fs::write(checkout.join("a.rs"), b"committed\n")?;
    git(&checkout, &["add", "."])?;
    git(&checkout, &["commit", "-m", "Synthetic base"])?;
    let root = checkout.to_str().context("fixture path")?;
    hub.pool
        .get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ('{MACHINE}', '{PROJECT}', '{root}');
             UPDATE session_variables
             SET variables = variables || '{{\"task_edited_files\": {{\"{HELD}\": [\"a.rs\"]}}}}'
             WHERE session_id = '{HOLDER}'"
        ))
        .await?;
    let (registry, _services) = assembled(&hub.pool)?;
    let release = || {
        call(
            &registry,
            "release_task_claim",
            COORDINATOR,
            json!({"task_id": "#1", "holder_session_ref": HOLDER, "reason": "stalled holder"}),
        )
    };

    std::fs::write(checkout.join("a.rs"), b"uncommitted\n")?;
    let refused = release().await;
    assert_eq!(
        refused,
        json!({
            "error": "Task has uncommitted attributed files",
            "error_code": "task_has_uncommitted_changes",
            "paths": [format!("{root}/a.rs")],
        })
    );
    assert_eq!(hub.holder(HELD).await?, Some(HOLDER.to_owned()));

    git(&checkout, &["commit", "-am", "Synthetic work"])?;
    let released = release().await;
    assert_eq!(released["released_from_session_id"], HOLDER, "{released}");
    assert_eq!(hub.holder(HELD).await?, None);
    Ok(())
}
