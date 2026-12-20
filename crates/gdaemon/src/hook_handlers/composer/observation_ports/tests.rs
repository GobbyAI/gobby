//! A denied tool call never runs, so its pending Git-operation claim, its task binding and its
//! shared-worktree entries end with the denial.
//! The denial payload is synthetic: it follows the CLI's documented hook input, and no real
//! payload has been captured.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::definitions::{DefinitionsUnavailable, RuleTriggerEvent, StoredRule};
use gobby_workflows::engine::RuleHelpers;
use gobby_workflows::engine::compiled::{
    CompiledRuleSource, CompiledRules, RevisionVector, rule_functions,
};
use gobby_workflows::engine::observers::task_bindings::{self, AdmittedSession, BindingStart};
use gobby_workflows::engine::pass::{Outcome, PassDriver, PassInput};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEventType, correlate_hook_lifecycle};
use gobby_workflows::seams::{
    CheckoutReads, LocalCheckout, NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest,
};
use gobby_workflows::templates::Templates;
use serde_json::{Map, Value, json};

use super::*;
use crate::front_door::hook_runtime::git_operation_ownership::{
    GitOperationOwnership, GitOperationScope, HubGitOperationHost,
};
use crate::hook_fact_reads::HookFactReads;
use crate::hook_handlers::observation::permission_denied;
use crate::hook_handlers::session_start::materialize::LifecycleRow;
use crate::hook_handlers::session_start::response::StartEffect;
use crate::hook_rule_queries::evaluate_hook_task_pass;

const HUB: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000001);
const USER: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000002);
const PROJECT: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000003);
const SESSION: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000004);
const NEIGHBOR: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000005);
const HELD_TASK: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000006);
const OTHER_TASK: Uuid = Uuid::from_u128(0x26948000_0000_4000_8000_000000000007);
const DENIED: &str = "toolu_denied";
const NEXT: &str = "toolu_next";
const ROOT: &str = "/fixture/checkout";
const SHARED: &str = "/fixture/worktree";

struct NoCatalog;

impl SessionStartRuntime for NoCatalog {
    fn schedule_compact_continuation<'a>(&'a self, _: &'a LifecycleRow) -> StartEffect<'a> {
        panic!("a denial schedules no continuation")
    }

    fn resolve_model<'a>(&'a self, _: SessionSource, _: &'a str) -> BoxFut<'a, Option<String>> {
        panic!("a denial resolves no model")
    }
}

struct NoUsage;

impl UsageBroadcast for NoUsage {
    fn publish<'a>(&'a self, _: WakeBinding<'a>, _: Option<&'a str>) -> BoxFut<'a, ()> {
        panic!("a denial publishes no usage")
    }
}

struct NoNode;

impl NodeCheckoutBackend for NoNode {
    fn read(&mut self, _: Uuid, _: NodeRequest) -> Result<NodeReply, NodeReadError> {
        Err(NodeReadError::TransportClosed)
    }
}

fn external(session: Uuid) -> &'static str {
    if session == SESSION {
        "denied-owner"
    } else {
        "denied-neighbor"
    }
}

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

/// Two live sessions of one machine and project, the first holding `entries`.
async fn seed(pool: &Pool, entries: &Value) -> anyhow::Result<()> {
    let client = pool.get().await?;
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'denied@example.invalid', 'Fixture', 'unused')",
            &[&USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&HUB, &USER],
        )
        .await?;
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'denied-fixture')",
            &[&PROJECT],
        )
        .await?;
    for session in [SESSION, NEIGHBOR] {
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                 VALUES ($1, $2, $3, 'claude', $4, 'active')",
                &[&session, &external(session), &HUB, &PROJECT],
            )
            .await?;
    }
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&SESSION, &json!({"git_operation_ownership": entries})],
        )
        .await?;
    Ok(())
}

fn run(
    entries: Value,
    body: impl AsyncFnOnce(Arc<Pool>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let database = database()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-denied-git-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            seed(&pool, &entries).await?;
            body(pool).await
        })
}

async fn entries(pool: &Pool) -> anyhow::Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT variables -> 'git_operation_ownership' FROM session_variables
             WHERE session_id = $1",
            &[&SESSION],
        )
        .await?
        .try_get(0)?)
}

fn pending(call: &str, previous: Value) -> Value {
    json!({
        "call_id": call, "pending": true, "started_at": 1.5, "before": null,
        "before_hashes": {}, "continuing": previous.is_object(), "previous": previous,
    })
}

/// One denial as the adapter hands it on: the payload's call id fills the lifecycle fields.
fn denial(call: Option<&str>, session: Option<Uuid>) -> HookEvent {
    let mut data = json!({
        "tool_name": "Bash", "tool_input": {"command": "git merge topic"}, "reason": "denied",
    });
    if let Some(call) = call {
        data["tool_use_id"] = json!(call);
    }
    let mut metadata = Map::new();
    if let Some(session) = session {
        metadata.insert("_platform_session_id".into(), json!(session.to_string()));
    }
    let mut event = HookEvent {
        event_type: HookEventType::PermissionDenied,
        session_id: external(session.unwrap_or(SESSION)).to_owned(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: data.as_object().cloned().unwrap_or_default(),
        machine_id: Some(HUB.to_string()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_string()),
        task_id: None,
        workflow_id: None,
        metadata,
        lifecycle: Default::default(),
    };
    correlate_hook_lifecycle(&mut event);
    event
}

/// Handle one denial through the native ports, admitted as `bound`.
async fn deny(pool: &Pool, mut event: HookEvent, bound: Option<Uuid>) -> anyhow::Result<()> {
    let status: StatusSink = Arc::new(|_| {});
    let rows = HookRows::new(pool, &status, None, HUB);
    let ports = NativeObservation {
        pool,
        rows: &rows,
        status: &status,
        binding: bound.map(|session| WakeBinding {
            session,
            scope: HookMutationScope {
                machine_id: HUB,
                project_id: PROJECT,
            },
            source: "claude",
            external_id: external(session),
        }),
        models: &NoCatalog,
        usage: &NoUsage,
    };
    permission_denied(&mut event, &ports).await?;
    Ok(())
}

/// A denial that must leave the first session's claim exactly as it was.
fn keeps_the_claim(event: HookEvent, bound: Option<Uuid>) -> anyhow::Result<()> {
    let held = json!({ROOT: pending(DENIED, Value::Null)});
    run(held.clone(), async |pool| {
        deny(&pool, event, bound).await?;
        assert_eq!(entries(&pool).await?, held);
        Ok(())
    })
}

fn checkout(root: &Path) -> anyhow::Result<()> {
    std::fs::create_dir(root.join(".gobby"))?;
    std::fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    let status = Command::new("git")
        .current_dir(root)
        .args(["init", "-q", "-b", "main"])
        .status()?;
    anyhow::ensure!(status.success(), "git init failed");
    Ok(())
}

#[test]
fn a_denied_call_releases_its_claim_so_the_next_git_call_begins() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    checkout(&root)?;
    let root = root
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("the checkout path is not UTF-8"))?;
    run(json!({}), async |pool| {
        pool.get()
            .await?
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1, $2, $3)",
                &[&HUB, &PROJECT, &root],
            )
            .await?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let reads = HookFactReads::new(
            Arc::clone(&pool),
            EpochScope::Local,
            PROJECT,
            SESSION,
            Some(HUB),
            deadline,
            || NoNode,
        );
        let scope = GitOperationScope {
            session_id: SESSION,
            machine_id: HUB,
        };
        let host = HubGitOperationHost::new(Arc::clone(&pool), &reads, scope, deadline);
        let git = GitOperationOwnership::new(&host);
        git.begin_git_operation_call(scope, DENIED, &[root]).await?;
        assert_eq!(entries(&pool).await?[root]["call_id"], json!(DENIED));

        deny(&pool, denial(Some(DENIED), Some(SESSION)), Some(SESSION)).await?;

        let next = git.begin_git_operation_call(scope, NEXT, &[root]).await;
        assert_eq!(next, Ok(()), "the denied call still holds the checkout");
        assert_eq!(entries(&pool).await?[root]["call_id"], json!(NEXT));
        Ok(())
    })
}

#[test]
fn a_denied_continuation_restores_the_operation_it_continued() -> anyhow::Result<()> {
    let merge = json!({
        "call_id": "toolu_merge", "identity": "merge-identity", "started_at": 1.5, "hashes": {},
    });
    let claims = json!({ROOT: pending(DENIED, merge.clone())});
    run(claims, async |pool| {
        deny(&pool, denial(Some(DENIED), Some(SESSION)), Some(SESSION)).await?;
        assert_eq!(entries(&pool).await?, json!({ROOT: merge}));
        Ok(())
    })
}

#[test]
fn a_denial_of_another_call_keeps_the_claim() -> anyhow::Result<()> {
    keeps_the_claim(denial(Some(NEXT), Some(SESSION)), Some(SESSION))
}

#[test]
fn a_denial_in_another_session_keeps_the_claim() -> anyhow::Result<()> {
    keeps_the_claim(denial(Some(DENIED), Some(NEIGHBOR)), Some(NEIGHBOR))
}

#[test]
fn a_denial_naming_a_session_it_is_not_bound_to_keeps_the_claim() -> anyhow::Result<()> {
    keeps_the_claim(denial(Some(DENIED), Some(SESSION)), Some(NEIGHBOR))
}

#[test]
fn a_denial_without_a_call_id_keeps_the_claim() -> anyhow::Result<()> {
    keeps_the_claim(denial(None, Some(SESSION)), Some(SESSION))
}

#[test]
fn a_denial_without_a_bound_session_keeps_the_claim() -> anyhow::Result<()> {
    keeps_the_claim(denial(Some(DENIED), None), None)
}

async fn store(pool: &Pool, session: Uuid, variables: &Value) -> anyhow::Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)
             ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
            &[&session, variables],
        )
        .await?;
    Ok(())
}

async fn stored(pool: &Pool, session: Uuid) -> anyhow::Result<Value> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await?
        .try_get(0)?)
}

/// A synthetic rule that refuses a tool call while a running call fences the requested task.
struct SelectionFence;

impl CompiledRuleSource for SelectionFence {
    async fn revisions(&self) -> Result<RevisionVector, DefinitionsUnavailable> {
        Ok(RevisionVector {
            rules: 1,
            agents: 1,
            step_workflows: 1,
        })
    }

    async fn load(
        &self,
        _: &[RuleTriggerEvent],
        _: Option<Uuid>,
    ) -> Result<Vec<StoredRule>, DefinitionsUnavailable> {
        Ok(vec![StoredRule {
            id: Uuid::from_u128(1),
            project_id: None,
            name: "fixture-selection-fence".into(),
            priority: 1,
            definition: Some(json!({
                "event": "before_tool",
                "mandatory": true,
                "when": "pending_selection_fence_calls(variables.requested_task)",
                "effects": [{"type": "block", "reason": "A bound tool call is pending"}],
            })),
            tags: Vec::new(),
            source: "installed".into(),
        }])
    }
}

/// How a claim of the other task is judged against the first session's stored variables.
async fn claim_of_the_other_task(pool: &Pool) -> anyhow::Result<Outcome> {
    let mut variables = stored(pool, SESSION)
        .await?
        .as_object()
        .cloned()
        .unwrap_or_default();
    variables.insert("requested_task".into(), json!(OTHER_TASK));
    let local = LocalCheckout::default();
    let mut node = NoNode;
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut node);
    let driver = PassDriver::new(CompiledRules::new(
        Arc::new(rule_functions),
        Arc::new(Templates::new()),
    ));
    let input = PassInput {
        triggers: &[RuleTriggerEvent::BeforeTool],
        event_type: "before_tool",
        project_id: Some(PROJECT),
        project_path: None,
        data: &Map::new(),
        metadata: &Map::new(),
        variables: &variables,
        is_spawned_agent: false,
        agent: None,
        tool_classes: &ToolClassPolicy::default(),
        host: &RuleHelpers::new(),
        path_host: None,
        can_rewrite_input: false,
    };
    Ok(
        evaluate_hook_task_pass(pool, &driver, &SelectionFence, &input, &mut reads, None)
            .await?
            .outcome,
    )
}

#[test]
fn a_denied_bash_call_no_longer_fences_the_next_task_claim() -> anyhow::Result<()> {
    run(json!({}), async |pool| {
        pool.get()
            .await?
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num)
                 VALUES ($1, $3, 'Held', 1), ($2, $3, 'Other', 2)",
                &[&HELD_TASK, &OTHER_TASK, &PROJECT],
            )
            .await?;
        let selected = json!({
            "active_task_id": HELD_TASK,
            "claimed_tasks": {HELD_TASK.to_string(): "#1"},
            "task_selection_history": [
                {"epoch": "1970-01-01T00:00:00+00:00", "task_id": HELD_TASK},
            ],
        });
        store(&pool, SESSION, &selected).await?;
        let mut begin = denial(Some(DENIED), Some(SESSION));
        begin.event_type = HookEventType::BeforeTool;
        let admitted = AdmittedSession {
            session_id: SESSION,
            execution_machine_id: HUB,
            project_id: PROJECT,
            source: "claude",
            external_id: external(SESSION),
        };
        let started = task_bindings::start(&pool, admitted, &begin).await?;
        assert_eq!(started, BindingStart::Accepted);
        assert_eq!(
            claim_of_the_other_task(&pool).await?,
            Outcome::Block,
            "a running call fences the claim"
        );

        deny(&pool, denial(Some(DENIED), Some(SESSION)), Some(SESSION)).await?;

        assert_eq!(
            claim_of_the_other_task(&pool).await?,
            Outcome::ZeroMatch,
            "the denied call still fences the claim"
        );
        Ok(())
    })
}

fn entry(root: &str) -> Value {
    json!({
        "root": root, "started_at": 1.5, "attributable": false,
        "overlapped": false, "dirty": {}, "task_started_at": null,
    })
}

/// Deny one call while both sessions hold calls in a shared worktree. The neighbor's calls
/// must stay exactly as they were, with no overlap mark from a call that never ran.
fn denial_leaves(event: HookEvent, calls: Value, left: Value) -> anyhow::Result<()> {
    run(json!({}), async |pool| {
        store(&pool, SESSION, &json!({"worktree_shell_calls": calls})).await?;
        // The same call id on purpose: only the session separates the two.
        let peer = json!({"worktree_shell_calls": {
            DENIED: entry(SHARED), format!("edit:{DENIED}:{SHARED}"): entry(SHARED),
        }});
        store(&pool, NEIGHBOR, &peer).await?;

        deny(&pool, event, Some(SESSION)).await?;

        assert_eq!(stored(&pool, SESSION).await?["worktree_shell_calls"], left);
        assert_eq!(stored(&pool, NEIGHBOR).await?, peer);
        Ok(())
    })
}

#[test]
fn a_denied_edit_drops_only_its_own_reservations() -> anyhow::Result<()> {
    let next = format!("edit:{NEXT}:{SHARED}");
    // A longer id that starts with the denied one must not match.
    let longer = format!("edit:{DENIED}_2:{SHARED}");
    let mut event = denial(Some(DENIED), Some(SESSION));
    event.data.insert("tool_name".into(), json!("Edit"));
    event.data.insert(
        "tool_input".into(),
        json!({"file_path": format!("{SHARED}/a.txt")}),
    );
    denial_leaves(
        event,
        json!({
            format!("edit:{DENIED}:{SHARED}"): entry(SHARED),
            format!("edit:{DENIED}:{ROOT}"): entry(ROOT),
            next.clone(): entry(SHARED),
            longer.clone(): entry(SHARED),
        }),
        json!({next: entry(SHARED), longer: entry(SHARED)}),
    )
}

#[test]
fn a_denied_bash_call_drops_only_its_own_entry() -> anyhow::Result<()> {
    denial_leaves(
        denial(Some(DENIED), Some(SESSION)),
        json!({DENIED: entry(SHARED), NEXT: entry(SHARED)}),
        json!({NEXT: entry(SHARED)}),
    )
}

/// Guard: another call, no call id, an unbound session, and a session it is not bound to.
#[test]
fn a_denial_that_names_no_call_of_this_session_keeps_every_entry() -> anyhow::Result<()> {
    let held = json!({
        "task_tool_bindings": {format!("claude:{DENIED}"): {
            "pending": true, "background": false, "fences_switch": true, "anonymous": false,
            "source": "claude", "task_id": HELD_TASK, "tool_name": "Bash",
            "started_at": 1.5, "checkout_tasks": {},
        }},
        "worktree_shell_calls": {
            DENIED: entry(SHARED), format!("edit:{DENIED}:{SHARED}"): entry(SHARED),
        },
    });
    run(json!({}), async |pool| {
        store(&pool, SESSION, &held).await?;
        for (event, bound) in [
            (denial(Some(NEXT), Some(SESSION)), Some(SESSION)),
            (denial(None, Some(SESSION)), Some(SESSION)),
            (denial(Some(DENIED), None), None),
            (denial(Some(DENIED), Some(SESSION)), Some(NEIGHBOR)),
        ] {
            deny(&pool, event, bound).await?;
            assert_eq!(stored(&pool, SESSION).await?, held);
        }
        Ok(())
    })
}

/// Guard: a denied read of a background job has no binding of its own. The job it names and an
/// anonymous call of the same tool are still running, so neither may end.
#[test]
fn a_denied_job_read_keeps_the_job_and_an_anonymous_call() -> anyhow::Result<()> {
    let held = json!({"task_tool_bindings": {
        "claude:toolu_job": {
            "pending": true, "background": true, "fences_switch": true, "anonymous": false,
            "source": "claude", "task_id": HELD_TASK, "tool_name": "Bash",
            "aliases": ["claude:job:job-1", format!("claude:{DENIED}")],
        },
        "claude:anonymous:1970-01-01T00:00:00+00:00": {
            "pending": true, "background": false, "fences_switch": false, "anonymous": true,
            "source": "claude", "task_id": HELD_TASK, "tool_name": "TaskOutput",
            "selection_count": 0,
        },
    }});
    let mut event = denial(Some(DENIED), Some(SESSION));
    event.data.insert("tool_name".into(), json!("TaskOutput"));
    event
        .data
        .insert("tool_input".into(), json!({"task_id": "job-1"}));
    run(json!({}), async |pool| {
        store(&pool, SESSION, &held).await?;
        deny(&pool, event, Some(SESSION)).await?;
        assert_eq!(stored(&pool, SESSION).await?, held);
        Ok(())
    })
}

/// One denial ends all the call holds and nothing of another call. A part whose stored value
/// is malformed stays as it is and does not stop the others.
#[test]
fn a_denial_settles_every_part_of_its_own_call_only() -> anyhow::Result<()> {
    let running = json!({"pending": true, "background": false, "fences_switch": true});
    let ended = json!({"pending": false, "background": false, "fences_switch": true});
    let [own, other] = [DENIED, NEXT].map(|id| format!("claude:{id}"));
    let bindings = |denied: &Value| json!({own.clone(): denied, other.clone(): running});
    let claims = json!({
        ROOT: pending(DENIED, Value::Null), SHARED: pending(NEXT, Value::Null),
    });
    let left = json!({SHARED: pending(NEXT, Value::Null)});
    run(json!({}), async |pool| {
        for (before, after) in [(claims, left), (json!("malformed"), json!("malformed"))] {
            let held = json!({
                "git_operation_ownership": before,
                "task_tool_bindings": bindings(&running),
                "worktree_shell_calls": {DENIED: entry(SHARED), NEXT: entry(SHARED)},
            });
            store(&pool, SESSION, &held).await?;
            deny(&pool, denial(Some(DENIED), Some(SESSION)), Some(SESSION)).await?;
            let settled = json!({
                "git_operation_ownership": after,
                "task_tool_bindings": bindings(&ended),
                "worktree_shell_calls": {NEXT: entry(SHARED)},
            });
            assert_eq!(stored(&pool, SESSION).await?, settled);
        }
        Ok(())
    })
}
