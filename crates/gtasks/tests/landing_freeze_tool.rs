//! The dormant `gobby-tasks-ops` `set_landing_freeze` (`mcp_proxy/tools/tasks/_landing.py:27-170`).
//!
//! Oracles: the descriptor, brief and listing place come from the recorded
//! `tasks_mcp_schema_set_landing_freeze` and `tasks_mcp_list_tools_gobby_tasks_ops` cases, and
//! three answers from the recorded REST cases. The other rows mirror
//! `tests/mcp_proxy/tools/tasks/test_landing_tools.py`, with the exact refusal texts of
//! `_landing.py` and `tasks/lifecycle_access.py`.
//!
//! The stored freeze, the claim that binds it and the write are judged under one hold of
//! Python's landing lock, `main_checkout_landing:<project>`. The calling session is the verified
//! caller, as the commit tools take it, where Python reads its request context. Each hub row
//! leaves the tool one free pool connection, so a call that needs a second one while it waits
//! for or holds the lock fails.
mod support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use gobby_core::daemon_git::DaemonGit;
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{DedicatedSession, Pool, PoolSettings};
use gobby_core::tool_outcomes::{ToolOutcomeStatus, classify_raw_tool_result};
use gobby_tasks::landing_freeze::{
    FreezeRequest, LandingFreeze, freeze_path, read_freeze, write_freeze,
};
use gobby_tasks::mcp::{
    compose, landing_freeze_candidate_fragments, read_fragments, write_fragments,
};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use support::{CHILD, FOREIGN, FOREIGN_PROJECT, PROJECT, ROOT, with_database_url};

const OPS: &str = "gobby-tasks-ops";
const TOOL: &str = "set_landing_freeze";
const APPLICATION: &str = "gobby-gdaemon-landing-freeze-test";
const UNREACHABLE: &str = "postgresql://test@127.0.0.1:1/test";
const MACHINE: &str = "7e000000-0000-4000-8000-000000000001";
const AWAY_MACHINE: &str = "7e000000-0000-4000-8000-000000000002";
/// Holds the claim on [`ROOT`].
const HOLDER: &str = "7e000000-0000-4000-8000-0000000000a1";
const OTHER: &str = "7e000000-0000-4000-8000-0000000000a2";
/// The holder's child, in the foreign project.
const DESCENDANT: &str = "7e000000-0000-4000-8000-0000000000a3";
const AWAY: &str = "7e000000-0000-4000-8000-0000000000a4";
const UNKNOWN_TASK: &str = "00000000-0000-4000-8000-000000000001";

macro_rules! contract {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../tests/contracts/v3/",
            $name,
            ".json"
        )))
        .expect("recorded case")
    };
}

fn structured(recorded: &Value) -> Value {
    recorded["response"]["result"]["structuredContent"].clone()
}

/// The answer of Python's REST tool route to a tool's bare `result`
/// (`servers/routes/mcp/endpoints/execution.py:79-92`, `:141-193`). A refusal already carries
/// its `success`.
fn rest_payload(result: Value) -> Value {
    if classify_raw_tool_result(&result).status == ToolOutcomeStatus::Failed {
        return result;
    }
    json!({"success": true, "result": result})
}

/// The smallest pool the native share allows.
fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: APPLICATION.into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

fn registry(pool: Arc<Pool>) -> Result<ToolRegistry> {
    Ok(ToolRegistry::new(compose(
        landing_freeze_candidate_fragments(pool, Arc::new(DaemonGit::new()), MACHINE.to_owned()),
    ))?)
}

/// A call dispatched for `session`, verified as it.
fn session(session: &str) -> ToolContext {
    ToolContext {
        session_id: Some(session.to_owned()),
        project_id: Some(PROJECT.to_owned()),
        machine_id: Some(MACHINE.to_owned()),
        caller: Some(ToolCaller::Session {
            session_id: session.to_owned(),
            project_id: PROJECT.to_owned(),
            user_id: None,
        }),
        ..ToolContext::default()
    }
}

fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn bound(task: &str) -> Value {
    json!({
        "success": false,
        "error_code": "landing_freeze_bound",
        "task_id": task,
        "error": format!(
            "The landing freeze is bound to task {task}; only its claim holder may change it. An \
             operator clears it from the checkout with `gobby rollback hold clear`"
        ),
    })
}

fn claim_required(task: &str) -> Value {
    json!({
        "success": false,
        "error_code": "landing_freeze_claim_required",
        "error": format!("Binding the landing freeze to task {task} requires its claim"),
    })
}

/// A temporary directory, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Result<Self> {
        let root =
            std::env::temp_dir().join(format!("gobby-landing-freeze-tool-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        Ok(Self(root.canonicalize()?))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git_init(args: &[&str]) -> Result<()> {
    let output = Command::new("/usr/bin/git")
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["init", "-q"])
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "git init: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// The seeded hub and a checkout of [`PROJECT`] whose common directory is outside it, so the
/// path must come from Git.
struct World {
    client: Client,
    registry: ToolRegistry,
    /// One of the pool's two connections, so the tool has a single free one.
    _held: DedicatedSession,
    checkout: PathBuf,
    common: PathBuf,
    _temp: Temp,
}

impl World {
    async fn new(client: Client, url: &str) -> Result<Self> {
        let temp = Temp::new()?;
        let checkout = temp.0.join("repo");
        let common = temp.0.join("store");
        git_init(&[
            "--separate-git-dir",
            common.to_str().context("UTF-8")?,
            checkout.to_str().context("UTF-8")?,
        ])?;
        client
            .batch_execute(&format!(
                "WITH owner AS (
                    INSERT INTO users (id, email, name, password_hash)
                    VALUES (gen_random_uuid(), 'landing-freeze@example.invalid', 'landing freeze',
                            'unused')
                    RETURNING id
                 )
                 INSERT INTO machines (id, hostname, owner_user_id)
                 SELECT machine.id::uuid, machine.name, owner.id
                 FROM owner, (VALUES ('{MACHINE}', 'current'), ('{AWAY_MACHINE}', 'away'))
                      AS machine(id, name);
                 INSERT INTO sessions
                    (id, external_id, machine_id, source, project_id, status, seq_num,
                     parent_session_id)
                 VALUES
                    ('{HOLDER}', 'freeze-holder', '{MACHINE}', 'codex', '{PROJECT}', 'active', 1,
                     NULL),
                    ('{OTHER}', 'freeze-other', '{MACHINE}', 'codex', '{PROJECT}', 'active', 2,
                     NULL),
                    ('{AWAY}', 'freeze-away', '{AWAY_MACHINE}', 'codex', '{PROJECT}', 'active', 3,
                     NULL),
                    ('{DESCENDANT}', 'freeze-descendant', '{MACHINE}', 'codex',
                     '{FOREIGN_PROJECT}', 'active', 1, '{HOLDER}');"
            ))
            .await?;
        client
            .execute(
                "INSERT INTO project_checkouts (machine_id, project_id, root_path)
                 VALUES ($1::text::uuid, $2::text::uuid, $3)",
                &[&MACHINE, &PROJECT, &checkout.to_str()],
            )
            .await?;
        let pool = pool(url)?;
        let world = Self {
            _held: pool.dedicated_session().await?,
            registry: registry(pool)?,
            client,
            checkout,
            common,
            _temp: temp,
        };
        world.claim(ROOT, Some(HOLDER)).await?;
        Ok(world)
    }

    async fn claim(&self, task: &str, holder: Option<&str>) -> Result<()> {
        self.client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&task, &holder],
            )
            .await?;
        Ok(())
    }

    async fn set(&self, caller: &str, args: Value) -> Result<Value> {
        call(&self.registry, session(caller), args).await
    }

    fn stored(&self) -> LandingFreeze {
        read_freeze(&self.common)
    }

    /// The holder's freeze, as Python's tests store it.
    fn freeze(&self, task: Option<&str>) -> Result<LandingFreeze> {
        Ok(write_freeze(
            &self.common,
            FreezeRequest {
                on: true,
                reason: "release hold",
                session_id: HOLDER,
                task_id: task,
            },
        )?)
    }

    /// Asserts a successful `answer` that stored this freeze, and nothing else. The registry
    /// hands on a successful answer without its `success`, as Python's does.
    fn assert_set(&self, answer: &Value, on: bool, reason: &str, caller: &str, task: Option<&str>) {
        let stored = self.stored();
        assert_eq!(
            (
                stored.on,
                stored.reason.as_str(),
                stored.set_by_session_id.as_deref(),
                stored.task_id.as_deref()
            ),
            (on, reason, Some(caller), task)
        );
        // Compared as text, so the key order counts.
        assert_eq!(
            answer.to_string(),
            json!({
                "freeze": {
                    "on": on,
                    "reason": reason,
                    "set_by_session_id": caller,
                    "set_at": stored.set_at,
                    "task_id": task,
                },
                "path": freeze_path(&self.common),
            })
            .to_string()
        );
    }

    /// Asserts that `answer` is `expected` and the stored freeze is still `before`.
    fn assert_refused(&self, answer: &Value, expected: &Value, before: &LandingFreeze) {
        assert_eq!(answer.to_string(), expected.to_string());
        assert_eq!(&self.stored(), before);
    }

    /// The landing lock, taken by its Python key on the test's own connection.
    async fn lock(&self, project: &str) -> Result<bool> {
        Ok(self
            .client
            .query_one(
                "SELECT pg_try_advisory_lock(hashtext($1))",
                &[&format!("main_checkout_landing:{project}")],
            )
            .await?
            .get(0))
    }

    async fn unlock(&self, project: &str) -> Result<()> {
        let released: bool = self
            .client
            .query_one(
                "SELECT pg_advisory_unlock(hashtext($1))",
                &[&format!("main_checkout_landing:{project}")],
            )
            .await?
            .get(0);
        ensure!(released, "the test held the landing lock");
        Ok(())
    }

    /// Returns once the tool's connection has tried the landing lock.
    async fn waiting(&self) -> Result<()> {
        for _ in 0..500 {
            let tried: bool = self
                .client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE datname = current_database() AND application_name = $1
                       AND query LIKE '%pg_try_advisory_lock%')",
                    &[&APPLICATION],
                )
                .await?
                .get(0);
            if tried {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::bail!("the call never tried the landing lock")
    }

    /// Calls as `caller` while the test holds the landing lock, runs `change` once the call is
    /// waiting, checks that the wait left the stored freeze alone, then lets the call finish.
    async fn set_after(
        &self,
        caller: &str,
        args: Value,
        change: impl AsyncFnOnce(&Self) -> Result<()>,
    ) -> Result<Value> {
        ensure!(self.lock(PROJECT).await?, "the landing lock is free");
        let (answer, changed) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(self.set(caller, args), async {
                self.waiting().await?;
                change(self).await?;
                let before = self.stored();
                tokio::time::sleep(Duration::from_millis(200)).await;
                ensure!(self.stored() == before, "the call wrote without the lock");
                self.unlock(PROJECT).await
            })
        })
        .await?;
        changed?;
        answer
    }
}

async fn call(registry: &ToolRegistry, context: ToolContext, args: Value) -> Result<Value> {
    registry
        .call(OPS, TOOL, context, args)
        .await
        .map_err(|error| anyhow::anyhow!("{TOOL}: {error}"))
}

fn with_world(test: impl AsyncFnOnce(World) -> Result<()>) -> Result<()> {
    with_database_url(async |client, url| test(World::new(client, &url).await?).await)
}

/// One call on an unreachable hub: an answer proves the check comes before any read.
fn unread(context: ToolContext, args: Value) -> Result<Value> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(call(&registry(pool(UNREACHABLE)?)?, context, args))
}

#[test]
fn descriptor_matches_python_and_stays_dormant() -> Result<()> {
    let pool = pool(UNREACHABLE)?;
    let mut production = read_fragments(Arc::clone(&pool));
    production.extend(write_fragments(Arc::clone(&pool)));
    let production = ToolRegistry::new(compose(production))?;
    assert!(production.tool(OPS, TOOL).is_none(), "{TOOL} is dormant");

    // Contributed first: the place in the listing comes from the slot.
    let mut fragments = landing_freeze_candidate_fragments(
        Arc::clone(&pool),
        Arc::new(DaemonGit::new()),
        MACHINE.to_owned(),
    );
    fragments.extend(read_fragments(pool));
    let registry = ToolRegistry::new(compose(fragments))?;
    let registered = registry.tool(OPS, TOOL).context("the freeze tool")?;
    let listing = structured(&contract!("tasks_mcp_list_tools_gobby_tasks_ops"))["tools"]
        .as_array()
        .context("recorded tools")?
        .clone();
    let actual: Vec<&str> = registry.tools(OPS).map(|tool| tool.name()).collect();
    let expected: Vec<&str> = listing
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .filter(|name| actual.contains(name))
        .collect();
    assert_eq!(actual, expected);

    let schema = structured(&contract!("tasks_mcp_schema_set_landing_freeze"))["tool"].clone();
    assert_eq!(registered.description(), schema["description"]);
    assert_eq!(registered.input_schema(), &schema["inputSchema"]);
    let listed = listing
        .iter()
        .find(|entry| entry["name"] == TOOL)
        .context("the freeze tool in the recording")?;
    assert_eq!(
        registered.brief().map(Value::from),
        Some(listed["brief"].clone())
    );
    assert!(!registered.read_only());
    Ok(())
}

#[test]
fn a_call_without_a_session_is_refused_before_any_read() -> Result<()> {
    let none = ToolContext {
        session_id: None,
        ..session(HOLDER)
    };
    for caller in [
        None,
        Some(ToolCaller::ApiKey {
            user_id: UNKNOWN_TASK.to_owned(),
        }),
        Some(ToolCaller::Browser {
            user_id: UNKNOWN_TASK.to_owned(),
        }),
        Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        }),
    ] {
        let context = ToolContext {
            caller: caller.clone(),
            ..none.clone()
        };
        // Python's first check: it answers before the blank reason.
        assert_eq!(
            unread(context, json!({"on": true, "reason": " "}))?.to_string(),
            refusal("set_landing_freeze requires a calling session").to_string(),
            "{caller:?}"
        );
    }
    // A session nobody verified is no caller, nor is the one daemon-owned work carries.
    for caller in [
        None,
        Some(ToolCaller::DaemonOwned {
            launcher: LauncherScope::unbound(),
        }),
    ] {
        let unverified = ToolContext {
            caller: caller.clone(),
            ..session(HOLDER)
        };
        assert_eq!(
            unread(unverified, json!({"on": true, "reason": "release"}))?,
            refusal("set_landing_freeze requires a calling session"),
            "{caller:?}"
        );
    }
    Ok(())
}

#[test]
fn arguments_are_refused_in_pythons_order_before_any_read() -> Result<()> {
    let blank = refusal("Setting the landing freeze requires a reason");
    // `str.strip` also removes U+001C..U+001F.
    for reason in ["", "  ", "\u{1c}\n"] {
        for args in [
            json!({"on": true, "reason": reason}),
            json!({"on": true, "reason": reason, "task_id": ROOT}),
        ] {
            assert_eq!(
                unread(session(HOLDER), args)?.to_string(),
                blank.to_string()
            );
        }
    }
    // An empty task reference is still one, and a clear needs no reason.
    for task in [ROOT, ""] {
        assert_eq!(
            unread(
                session(HOLDER),
                json!({"on": false, "reason": "", "task_id": task})
            )?
            .to_string(),
            refusal("task_id binds the freeze only with on=true").to_string()
        );
    }
    Ok(())
}

#[test]
fn recorded_answers_are_replayed() -> Result<()> {
    with_world(async |world| {
        for recorded in [
            contract!("tasks_ops_set_landing_freeze_bad_state"),
            contract!("tasks_ops_set_landing_freeze_on"),
            contract!("tasks_ops_set_landing_freeze_off"),
        ] {
            let arguments = recorded["invocation"]["arguments"].clone();
            let mut answer = rest_payload(world.set(OTHER, arguments).await?);
            if let Some(result) = answer.get_mut("result") {
                assert_eq!(result["freeze"]["set_by_session_id"], OTHER);
                result["freeze"]["set_by_session_id"] = json!("@uuid:1@");
                result["freeze"]["set_at"] = json!("@ts:1@");
                result["path"] = json!("@mask@");
            }
            assert_eq!(
                answer.to_string(),
                recorded["response"].to_string(),
                "{}",
                recorded["name"]
            );
        }
        Ok(())
    })
}

#[test]
fn the_freeze_records_its_setter_then_its_clearer() -> Result<()> {
    with_world(async |world| {
        let set = world
            .set(HOLDER, json!({"on": true, "reason": " \u{1f}release\n"}))
            .await?;
        world.assert_set(&set, true, "release", HOLDER, None);
        let cleared = world
            .set(OTHER, json!({"on": false, "reason": "shipped"}))
            .await?;
        world.assert_set(&cleared, false, "shipped", OTHER, None);
        // Python asks a clear for no reason.
        let blank = world
            .set(OTHER, json!({"on": false, "reason": " "}))
            .await?;
        world.assert_set(&blank, false, "", OTHER, None);
        Ok(())
    })
}

/// An agent's bearer names its session as a session's own bearer does.
#[test]
fn an_agent_caller_sets_the_freeze_as_its_session() -> Result<()> {
    with_world(async |world| {
        let context = ToolContext {
            caller: Some(ToolCaller::Agent {
                session_id: HOLDER.to_owned(),
                project_id: PROJECT.to_owned(),
                user_id: None,
                agent_run_id: None,
            }),
            ..session(HOLDER)
        };
        let set = call(
            &world.registry,
            context,
            json!({"on": true, "reason": "release", "task_id": ROOT}),
        )
        .await?;
        world.assert_set(&set, true, "release", HOLDER, Some(ROOT));
        Ok(())
    })
}

/// The stored binding is judged for the verified caller alone: a call dispatched for the claim
/// holder by another session, or whose claims name a project the session is not in, changes
/// nothing. Native only: Python reads one session from its request context.
#[test]
fn a_dispatched_session_that_is_not_the_verified_one_changes_nothing() -> Result<()> {
    with_world(async |world| {
        let before = world.freeze(Some(ROOT))?;
        let caller = |session_id: &str, project_id: &str| {
            Some(ToolCaller::Session {
                session_id: session_id.to_owned(),
                project_id: project_id.to_owned(),
                user_id: None,
            })
        };
        let contexts = [
            ToolContext {
                caller: caller(OTHER, PROJECT),
                ..session(HOLDER)
            },
            ToolContext {
                caller: caller(HOLDER, FOREIGN_PROJECT),
                ..session(HOLDER)
            },
            ToolContext {
                project_id: Some(FOREIGN_PROJECT.to_owned()),
                caller: caller(HOLDER, FOREIGN_PROJECT),
                ..session(HOLDER)
            },
        ];
        for context in contexts {
            let answer = call(
                &world.registry,
                context.clone(),
                json!({"on": false, "reason": "shipped"}),
            )
            .await?;
            assert_eq!(answer["success"], json!(false), "{context:?}: {answer}");
            assert_eq!(world.stored(), before, "{context:?}");
        }
        Ok(())
    })
}

/// Python lets an operator act as a session it names (`_speaks_for_caller`), with that session's
/// standing and no more.
#[test]
fn a_key_or_browser_call_has_the_standing_of_the_session_it_names() -> Result<()> {
    with_world(async |world| {
        let user_id = || "7e000000-0000-4000-8000-0000000000b1".to_owned();
        for caller in [
            ToolCaller::ApiKey { user_id: user_id() },
            ToolCaller::Browser { user_id: user_id() },
        ] {
            let clear = async |named: &str| {
                let context = ToolContext {
                    caller: Some(caller.clone()),
                    ..session(named)
                };
                call(
                    &world.registry,
                    context,
                    json!({"on": false, "reason": "shipped"}),
                )
                .await
            };
            let before = world.freeze(Some(ROOT))?;
            world.assert_refused(&clear(OTHER).await?, &bound(ROOT), &before);
            // No such session, then one of another project.
            for named in ["7e000000-0000-4000-8000-0000000000ff", DESCENDANT] {
                let answer = clear(named).await?;
                assert_eq!(answer["success"], json!(false), "{named}: {answer}");
                assert_eq!(world.stored(), before, "{named}");
            }
            world.assert_set(&clear(HOLDER).await?, false, "shipped", HOLDER, None);
        }
        Ok(())
    })
}

#[test]
fn the_claim_holder_binds_the_freeze_by_any_reference() -> Result<()> {
    with_world(async |world| {
        for reference in [
            ROOT.to_owned(),
            "#1".to_owned(),
            "1".to_owned(),
            "seed-primary#1".to_owned(),
            format!("{PROJECT}#1"),
        ] {
            let set = world
                .set(
                    HOLDER,
                    json!({"on": true, "reason": reference, "task_id": reference}),
                )
                .await?;
            world.assert_set(&set, true, &reference, HOLDER, Some(ROOT));
            let cleared = world
                .set(HOLDER, json!({"on": false, "reason": "next"}))
                .await?;
            world.assert_set(&cleared, false, "next", HOLDER, None);
        }
        // A path reference, to a task with a parent.
        world.claim(CHILD, Some(HOLDER)).await?;
        let set = world
            .set(
                HOLDER,
                json!({"on": true, "reason": "path", "task_id": "1.2"}),
            )
            .await?;
        world.assert_set(&set, true, "path", HOLDER, Some(CHILD));
        Ok(())
    })
}

#[test]
fn binding_requires_the_callers_own_claim() -> Result<()> {
    with_world(async |world| {
        let before = world.freeze(None)?;
        let bind = |task: &str| json!({"on": true, "reason": "other hold", "task_id": task});
        let answer = world.set(OTHER, bind(ROOT)).await?;
        world.assert_refused(&answer, &claim_required(ROOT), &before);
        // An unclaimed task, named by number: the answer names its UUID.
        let answer = world.set(HOLDER, bind("#2")).await?;
        world.assert_refused(&answer, &claim_required(CHILD), &before);
        Ok(())
    })
}

#[test]
fn binding_to_a_task_that_does_not_resolve_leaves_the_freeze_off() -> Result<()> {
    with_world(async |world| {
        let before = world.stored();
        assert!(!before.on);
        for (reference, error) in [
            ("#999999", "Task #999999 not found in project"),
            ("999999", "Task 999999 not found in project"),
            ("9.9", "Task with path '9.9' not found in project"),
            ("#x", "Invalid seq_num format: #x"),
            ("#0", "Invalid seq_num: #0 (must be positive)"),
            ("seed-primary#999999", "Task #999999 not found in project"),
            ("seed-primary#x", "Task seed-primary#x not found"),
            ("no-such-project#1", "Task no-such-project#1 not found"),
            (
                UNKNOWN_TASK,
                "Task 00000000-0000-4000-8000-000000000001 not found",
            ),
            ("synthetic", "Task synthetic not found"),
            ("", "Task  not found"),
        ] {
            let answer = world
                .set(
                    HOLDER,
                    json!({"on": true, "reason": "release hold", "task_id": reference}),
                )
                .await?;
            world.assert_refused(&answer, &refusal(error), &before);
        }
        Ok(())
    })
}

/// Another project's task is named only to a caller one of its owning sessions descends from
/// (lifecycle_access.py:120-158); the claim alone admits nobody. An admitted caller still needs
/// the claim.
#[test]
fn a_foreign_task_binds_only_for_an_admitted_claim_holder() -> Result<()> {
    with_world(async |world| {
        let before = world.stored();
        world.claim(FOREIGN, Some(HOLDER)).await?;
        for reference in [FOREIGN, "seed-other#1"] {
            let args = json!({"on": true, "reason": "foreign", "task_id": reference});
            let answer = world.set(HOLDER, args).await?;
            world.assert_refused(&answer, &refusal("task_not_found"), &before);
        }
        world
            .client
            .execute(
                "UPDATE tasks SET created_in_session_id = $2::text::uuid, \
                 claimed_by_session_id = $2::text::uuid WHERE id = $1::text::uuid",
                &[&FOREIGN, &DESCENDANT],
            )
            .await?;
        for reference in [FOREIGN, "seed-other#1"] {
            let args = json!({"on": true, "reason": "foreign", "task_id": reference});
            let answer = world.set(HOLDER, args.clone()).await?;
            world.assert_refused(&answer, &claim_required(FOREIGN), &before);
            // The other session is no ancestor.
            let answer = world.set(OTHER, args).await?;
            world.assert_refused(&answer, &refusal("task_not_found"), &before);
        }
        world.claim(FOREIGN, Some(HOLDER)).await?;
        let set = world
            .set(
                HOLDER,
                json!({"on": true, "reason": "foreign", "task_id": "seed-other#1"}),
            )
            .await?;
        world.assert_set(&set, true, "foreign", HOLDER, Some(FOREIGN));
        Ok(())
    })
}

#[test]
fn a_bound_freeze_refuses_every_change_from_another_session() -> Result<()> {
    with_world(async |world| {
        let before = world.freeze(Some(ROOT))?;
        world.claim(CHILD, Some(OTHER)).await?;
        for args in [
            json!({"on": true, "reason": "other hold"}),
            json!({"on": false, "reason": "shipped"}),
            // Its own claim on another task takes nothing over, and the stored binding is
            // judged before the named task.
            json!({"on": true, "reason": "other hold", "task_id": CHILD}),
            json!({"on": true, "reason": "other hold", "task_id": "#999999"}),
        ] {
            let answer = world.set(OTHER, args).await?;
            world.assert_refused(&answer, &bound(ROOT), &before);
        }
        Ok(())
    })
}

#[test]
fn the_claim_holder_changes_a_bound_freeze() -> Result<()> {
    with_world(async |world| {
        world.freeze(Some(ROOT))?;
        // Without a task the re-set keeps the binding.
        let kept = world
            .set(HOLDER, json!({"on": true, "reason": "new reason"}))
            .await?;
        world.assert_set(&kept, true, "new reason", HOLDER, Some(ROOT));
        let again = world
            .set(
                HOLDER,
                json!({"on": true, "reason": "still holding", "task_id": ROOT}),
            )
            .await?;
        world.assert_set(&again, true, "still holding", HOLDER, Some(ROOT));
        world.claim(CHILD, Some(HOLDER)).await?;
        let moved = world
            .set(
                HOLDER,
                json!({"on": true, "reason": "moved hold", "task_id": CHILD}),
            )
            .await?;
        world.assert_set(&moved, true, "moved hold", HOLDER, Some(CHILD));
        let cleared = world
            .set(HOLDER, json!({"on": false, "reason": "shipped"}))
            .await?;
        world.assert_set(&cleared, false, "shipped", HOLDER, None);
        Ok(())
    })
}

/// A bound task nobody holds, or that no longer resolves, has no claim holder.
#[test]
fn a_bound_freeze_without_a_claim_holder_refuses_everyone() -> Result<()> {
    with_world(async |world| {
        let clear = || json!({"on": false, "reason": "shipped"});
        world.claim(ROOT, None).await?;
        for task in [ROOT, UNKNOWN_TASK, "not a uuid"] {
            let before = world.freeze(Some(task))?;
            for caller in [HOLDER, OTHER] {
                let answer = world.set(caller, clear()).await?;
                world.assert_refused(&answer, &bound(task), &before);
            }
        }
        Ok(())
    })
}

#[test]
fn an_unbound_or_unreadable_freeze_belongs_to_nobody() -> Result<()> {
    with_world(async |world| {
        let set = world
            .set(OTHER, json!({"on": true, "reason": "release hold"}))
            .await?;
        world.assert_set(&set, true, "release hold", OTHER, None);
        let cleared = world
            .set(HOLDER, json!({"on": false, "reason": "shipped"}))
            .await?;
        world.assert_set(&cleared, false, "shipped", HOLDER, None);
        fs::write(freeze_path(&world.common), "{not json")?;
        let cleared = world
            .set(OTHER, json!({"on": false, "reason": "repaired"}))
            .await?;
        world.assert_set(&cleared, false, "repaired", OTHER, None);
        Ok(())
    })
}

/// The call waits for a landing that holds Python's lock, then judges the claim as it is after
/// the wait: the caller held it when the call began.
#[test]
fn a_change_judges_the_claim_after_waiting_for_the_landing_lock() -> Result<()> {
    with_world(async |world| {
        world.freeze(Some(ROOT))?;
        let answer = world
            .set_after(
                HOLDER,
                json!({"on": false, "reason": "shipped"}),
                async |world| world.claim(ROOT, Some(OTHER)).await,
            )
            .await?;
        assert_eq!(answer.to_string(), bound(ROOT).to_string());
        assert!(world.stored().on);
        Ok(())
    })
}

/// As above for the stored freeze: it was off when the call began.
#[test]
fn a_change_judges_the_stored_freeze_after_waiting_for_the_landing_lock() -> Result<()> {
    with_world(async |world| {
        let answer = world
            .set_after(
                OTHER,
                json!({"on": true, "reason": "other hold"}),
                async |world| world.freeze(Some(ROOT)).map(drop),
            )
            .await?;
        assert_eq!(answer.to_string(), bound(ROOT).to_string());
        assert_eq!(world.stored().reason, "release hold");
        Ok(())
    })
}

/// Another project's landing does not hold the call up, and no outcome keeps the lock.
#[test]
fn every_outcome_releases_the_landing_lock_of_its_own_project() -> Result<()> {
    with_world(async |world| {
        ensure!(world.lock(FOREIGN_PROJECT).await?, "the lock is free");
        let set = json!({"on": true, "reason": "release hold", "task_id": ROOT});
        for (caller, args, success) in [
            (HOLDER, set, true),
            (OTHER, json!({"on": false, "reason": "shipped"}), false),
            (
                HOLDER,
                json!({"on": true, "reason": "lost", "task_id": "#999999"}),
                false,
            ),
        ] {
            let answer = world.set(caller, args).await?;
            assert_eq!(answer["success"] != json!(false), success, "{answer}");
            assert!(world.lock(PROJECT).await?, "the lock is released: {answer}");
            world.unlock(PROJECT).await?;
        }
        world.unlock(FOREIGN_PROJECT).await
    })
}

#[test]
fn a_freeze_that_cannot_be_written_is_refused_and_releases_the_lock() -> Result<()> {
    with_world(async |world| {
        // A file where the freeze's directory goes.
        fs::write(world.common.join("gobby"), "")?;
        let answer = world
            .set(HOLDER, json!({"on": true, "reason": "release"}))
            .await?;
        // The rest of the text is the operating system's.
        assert_eq!(answer["success"], json!(false));
        let error = answer["error"].as_str().context("an error text")?;
        assert!(
            error.starts_with("Cannot write the landing freeze: "),
            "{error}"
        );
        assert!(world.lock(PROJECT).await?, "the lock is released");
        world.unlock(PROJECT).await
    })
}

#[test]
fn a_checkout_git_cannot_read_is_refused() -> Result<()> {
    with_world(async |world| {
        fs::remove_file(world.checkout.join(".git"))?;
        let answer = world
            .set(HOLDER, json!({"on": true, "reason": "release"}))
            .await?;
        assert_eq!(answer["success"], json!(false));
        let error = answer["error"].as_str().context("an error text")?;
        let prefix = format!(
            "Cannot resolve the git common dir of {}: fatal: not a git repository",
            world.checkout.display()
        );
        assert!(error.starts_with(&prefix), "{error}");
        assert_eq!(error, error.trim());
        assert!(!freeze_path(&world.common).exists());
        assert!(!freeze_path(&world.checkout).exists());
        Ok(())
    })
}

#[test]
fn a_project_without_a_local_checkout_is_refused() -> Result<()> {
    with_world(async |world| {
        let before = world.stored();
        let args = || json!({"on": true, "reason": "release"});
        let mut away = session(AWAY);
        away.machine_id = Some(AWAY_MACHINE.to_owned());
        let answer = call(&world.registry, away, args()).await?;
        let expected = json!({
            "success": false,
            "error": format!(
                "Project_checkout {PROJECT} belongs to machine {AWAY_MACHINE}, not current \
                 machine {MACHINE}"
            ),
            "error_code": "machine_ownership_mismatch",
            "resource_kind": "project_checkout",
            "resource_id": PROJECT,
            "owner_machine_id": AWAY_MACHINE,
            "current_machine_id": MACHINE,
        });
        world.assert_refused(&answer, &expected, &before);
        world
            .client
            .execute("DELETE FROM project_checkouts", &[])
            .await?;
        let answer = world.set(HOLDER, args()).await?;
        let expected = json!({
            "success": false,
            "error": format!("no checkout for machine {MACHINE} project {PROJECT}"),
            "error_type": "checkout_unresolved",
        });
        world.assert_refused(&answer, &expected, &before);
        Ok(())
    })
}
