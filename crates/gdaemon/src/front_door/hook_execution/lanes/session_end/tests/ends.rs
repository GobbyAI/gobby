//! RED-B1 rows: the session_end handler over the end services the lane binds. Each row seeds
//! its own database, ends one session and reads the rows the end leaves.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use gobby_core::postgres_pool::{Pool, PoolSettings, Transaction};
use gobby_core::write_fence::WriteFence;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::processor::Processor;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::{
    HUB, Homes, PROJECT, SESSION, USER, append, database, handles, homes, ops, processor_with,
    record, uuid, worker,
};
use crate::front_door::hook_execution::lanes::Lanes;
use crate::front_door::hook_execution::lanes::test_speech::EndlessSpeech;
use crate::hook_handlers::composer::end_ports::NativeEnd;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::session_end::{SessionEndBinding, SessionEndStep, session_end};
use crate::hook_handlers::shell_receipts::{
    OwnedPath, ShellCheckout, ShellEdits, ShellReceiptOwner, ShellWriteLedger,
};

const OTHER: &str = "5e5d0000-0000-4000-8000-000000000005";
const RUN: &str = "5e5d0000-0000-4000-8000-000000000006";
const PANE: &str = "5e5d0000-0000-4000-8000-000000000007";
const TASK: &str = "5e5d0000-0000-4000-8000-000000000008";
const FENCE: &str = "end-lane";
const EPIC: &str = "_agent_workspace_epic_dir";
const LINK_WAIT: Duration = Duration::from_secs(10);

mod completion;
mod cut;
mod decision;
mod settle;
mod sweep;

/// A ledger the graceful settle never reaches: it only types the receipt owner.
struct NoLedger;

impl ShellWriteLedger for NoLedger {
    async fn claimed_paths(
        &self,
        _: &Transaction<'_>,
        _: ShellCheckout<'_>,
        _: Option<&BTreeSet<String>>,
    ) -> anyhow::Result<BTreeMap<String, OwnedPath>> {
        Ok(BTreeMap::new())
    }
    async fn held_paths(
        &self,
        _: &Transaction<'_>,
        _: ShellCheckout<'_>,
        _: &BTreeSet<String>,
    ) -> anyhow::Result<BTreeSet<String>> {
        Ok(BTreeSet::new())
    }
    async fn record(&self, _: &Transaction<'_>, _: ShellEdits<'_>) -> anyhow::Result<()> {
        Ok(())
    }
}

/// What ingress would bind for the ended session.
struct Ended<'a> {
    reason: &'a str,
    cwd: Option<&'a Path>,
    status: &'a str,
    spawned: bool,
}

impl<'a> Ended<'a> {
    fn new(reason: &'a str) -> Self {
        Self {
            reason,
            cwd: None,
            status: "active",
            spawned: false,
        }
    }
}

struct Fixture {
    homes: Homes,
    pool: Arc<Pool>,
    lanes: Lanes,
    database_url: String,
}

impl Fixture {
    async fn sql(&self, statements: &str) -> anyhow::Result<()> {
        Ok(self.pool.get().await?.batch_execute(statements).await?)
    }

    /// The one JSON value `query` selects for `id`.
    async fn json(&self, query: &str, id: &str) -> anyhow::Result<Value> {
        let row = self
            .pool
            .get()
            .await?
            .query_one(query, &[&uuid(id)])
            .await?;
        Ok(row.try_get::<_, Option<Value>>(0)?.unwrap_or_default())
    }

    async fn variables(&self) -> anyhow::Result<Value> {
        self.json(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            SESSION,
        )
        .await
    }

    async fn status(&self) -> anyhow::Result<Value> {
        self.json(
            "SELECT to_jsonb(status) FROM sessions WHERE id = $1",
            SESSION,
        )
        .await
    }

    async fn pane(&self) -> anyhow::Result<Value> {
        self.json(
            "SELECT jsonb_build_array(state, session_id) FROM terminals WHERE id = $1",
            PANE,
        )
        .await
    }

    async fn steps(&self, session: &str) -> anyhow::Result<Value> {
        self.json(
            "SELECT to_jsonb(count(*)) FROM agent_step_instances WHERE session_id = $1",
            session,
        )
        .await
    }

    async fn commits(&self) -> anyhow::Result<Value> {
        self.json(
            "SELECT COALESCE(commits, '[]'::jsonb) FROM tasks WHERE id = $1",
            TASK,
        )
        .await
    }

    async fn seed_variables(&self, variables: Value) -> anyhow::Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                &[&uuid(SESSION), &variables],
            )
            .await?;
        Ok(())
    }

    async fn seed_steps(&self) -> anyhow::Result<()> {
        self.sql(&format!(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json) VALUES
                (gen_random_uuid(), '{SESSION}', 'end-lane-fixture', '{{}}'::jsonb),
                (gen_random_uuid(), '{OTHER}', 'end-lane-fixture', '{{}}'::jsonb)"
        ))
        .await
    }

    /// A live gobby-owned pane the ended session holds.
    async fn seed_pane(&self) -> anyhow::Result<()> {
        self.sql(&format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                 project_id, session_id, locator, locator_key, host_epoch)
             VALUES ('{PANE}', 'native', 'gobby', 'live', 'end-lane-spawn', '{HUB}',
                 '{PROJECT}', '{SESSION}', '{{\"host_terminal_id\": \"end-lane\"}}'::jsonb,
                 'end-lane-pane', 'end-lane-epoch')"
        ))
        .await
    }

    /// A running agent run whose child is the ended session.
    async fn seed_run(&self) -> anyhow::Result<()> {
        self.sql(&format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                 provider, prompt, status)
             VALUES ('{RUN}', '{HUB}', '{OTHER}', '{SESSION}', 'fixture', '', 'running');
             UPDATE sessions SET agent_run_id = '{RUN}', agent_depth = 1 WHERE id = '{SESSION}'"
        ))
        .await
    }

    async fn seed_task(&self, labels: Value) -> anyhow::Result<()> {
        self.pool
            .get()
            .await?
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, labels, validation_criteria)
                 VALUES ($1, $2, 'End lane fixture', 7, $3, 'fixture')",
                &[&uuid(TASK), &uuid(PROJECT), &labels],
            )
            .await?;
        Ok(())
    }

    /// Ends the fixture session through the handler and the lane's own end services, and
    /// requires the allow every accepted end answers.
    async fn end(&self, ended: Ended<'_>) -> anyhow::Result<()> {
        self.end_with(ended, None).await.map(|_| ())
    }

    async fn end_with(
        &self,
        ended: Ended<'_>,
        receipts: Option<&ShellReceiptOwner<NoLedger>>,
    ) -> anyhow::Result<HookResponse> {
        let processor = self.lanes.processor().context("the end lane's processor")?;
        let status: StatusSink = Arc::new(|_| {});
        let ports = NativeEnd {
            pool: &self.pool,
            status: &status,
            processor,
            services: self.lanes.end_services(),
            receipts,
            binding: Some((
                WakeBinding {
                    session: uuid(SESSION),
                    scope: scope(),
                    source: "claude",
                    external_id: "end-lane-live",
                },
                SessionEndBinding {
                    session_id: uuid(SESSION),
                    source: SessionSource::Claude,
                    session_type: "terminal".into(),
                    previous_status: Some(ended.status.into()),
                    native_child: false,
                    live_cli: false,
                    hub_local: true,
                    spawned: ended.spawned,
                    has_admitted_run: false,
                },
            )),
        };
        let mut event = HookEvent {
            event_type: HookEventType::SessionEnd,
            session_id: "end-lane-live".into(),
            source: SessionSource::Claude,
            timestamp: OffsetDateTime::UNIX_EPOCH,
            data: serde_json::Map::from_iter([("reason".into(), json!(ended.reason))]),
            machine_id: Some(HUB.into()),
            cwd: None,
            user_id: None,
            project_id: Some(PROJECT.into()),
            task_id: None,
            workflow_id: None,
            metadata: Default::default(),
            lifecycle: Default::default(),
        };
        if let Some(cwd) = ended.cwd {
            event.data.insert("cwd".into(), json!(cwd));
        }
        let response = session_end(&mut event, &ports)
            .await
            .map_err(|error| anyhow::anyhow!("the lane refused the session end: {error:?}"))?;
        assert_eq!(response.decision, HookDecision::Allow);
        Ok(response)
    }

    /// How many hold the pool. A link task owns a clone of it until its last write is done.
    fn pool_holders(&self) -> usize {
        Arc::strong_count(&self.pool)
    }

    /// Waits until every link task started since `holders` was read has ended.
    async fn links_end(&self, holders: usize) -> anyhow::Result<()> {
        tokio::time::timeout(LINK_WAIT, async {
            while self.pool_holders() > holders {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("a link task never ended")
    }
}

fn scope() -> HookMutationScope {
    HookMutationScope {
        machine_id: uuid(HUB),
        project_id: uuid(PROJECT),
    }
}

/// Runs `test` over a fenced pool and the production lanes. The job-tree stop blocks in
/// place, so the runtime has more than one thread.
fn run(test: impl AsyncFnOnce(Fixture) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let homes = homes()?;
    let database = database(&homes.transcript)?;
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(async {
            let settings = PoolSettings {
                max_size: 3,
                application_name: "gobby-gdaemon-end-lane-test".into(),
                acquire_timeout: Duration::from_secs(5),
            };
            let pool = Arc::new(
                Pool::build(database.url(), settings)?.with_fence(WriteFence::new(FENCE, 1)),
            );
            let lanes = Lanes::build(handles(Arc::clone(&pool), &homes), None);
            let fixture = Fixture {
                homes,
                pool,
                lanes,
                database_url: database.url().to_owned(),
            };
            fixture
                .sql(&format!(
                    "INSERT INTO deployment_runtime
                         (deployment_token, fencing_epoch, grant_signing_secret)
                         VALUES ('{FENCE}', 1, 'fixture');
                     UPDATE sessions SET created_at = now() - interval '1 hour'
                         WHERE id = '{SESSION}';
                     INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                         status, session_type, created_at)
                     VALUES ('{OTHER}', 'end-lane-other', '{HUB}', 'claude', '{PROJECT}',
                         'active', 'terminal', now())"
                ))
                .await?;
            test(fixture).await
        })
}

/// A repository in `cwd` whose one commit names the fixture task.
fn tagged_repo(cwd: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(cwd)?;
    for args in [
        &["init", "-q", "-b", "trunk"][..],
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "[end-lane-fixture-#7] work",
        ],
    ] {
        let output = std::process::Command::new("/usr/bin/git")
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs([
                ("PATH", "/usr/bin:/bin"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_AUTHOR_NAME", "Fixture"),
                ("GIT_AUTHOR_EMAIL", "fixture@example.invalid"),
                ("GIT_COMMITTER_NAME", "Fixture"),
                ("GIT_COMMITTER_EMAIL", "fixture@example.invalid"),
            ])
            .output()?;
        anyhow::ensure!(output.status.success(), "fixture git {args:?} failed");
    }
    Ok(())
}

async fn register_checkout(fixture: &Fixture, root: &Path) -> anyhow::Result<()> {
    let root = root.canonicalize()?;
    fixture
        .pool
        .get()
        .await?
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ($1, $2, $3)",
            &[
                &uuid(HUB),
                &uuid(PROJECT),
                &root.to_str().context("a UTF-8 checkout")?,
            ],
        )
        .await?;
    Ok(())
}

#[test]
fn spawned_clear_requests_the_run_cancel_and_keeps_the_terminal() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        fixture.seed_pane().await?;
        fixture
            .sql(&format!(
                "UPDATE sessions SET status = 'awaiting_handoff' WHERE id = '{SESSION}'"
            ))
            .await?;
        fixture
            .end(Ended {
                status: "awaiting_handoff",
                spawned: true,
                ..Ended::new("clear")
            })
            .await?;
        let intent = fixture
            .json(
                "SELECT jsonb_build_array(pending_terminal_action, pending_terminal_reason)
                 FROM agent_runs WHERE id = $1",
                RUN,
            )
            .await?;
        assert_eq!(intent, json!(["cancel", "user_cancelled"]));
        assert_eq!(fixture.status().await?, "expired");
        assert_eq!(fixture.pane().await?, json!(["live", SESSION]));
        Ok(())
    })
}

/// Only a clear ends a spawned seat that awaits its successor.
#[test]
fn spawned_exit_keeps_a_session_that_awaits_its_successor() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture
            .sql(&format!(
                "UPDATE sessions SET status = 'awaiting_handoff' WHERE id = '{SESSION}'"
            ))
            .await?;
        fixture
            .end(Ended {
                status: "awaiting_handoff",
                spawned: true,
                ..Ended::new("exit")
            })
            .await?;
        assert_eq!(fixture.status().await?, "awaiting_handoff");
        Ok(())
    })
}

#[test]
fn operator_clear_resets_the_identity_and_keeps_the_session() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_steps().await?;
        fixture
            .seed_variables(json!({
                "_agent_type": "end-lane-fixture",
                "_agent_definition_keys": ["end_lane_owned"],
                "end_lane_owned": 1,
                "end_lane_kept": 2,
            }))
            .await?;
        fixture.end(Ended::new("clear")).await?;
        let variables = fixture.variables().await?;
        assert_eq!(variables["_agent_type"], "default");
        assert_eq!(variables["end_lane_owned"], Value::Null);
        assert_eq!(variables["end_lane_kept"], 2);
        assert_eq!(fixture.steps(SESSION).await?, 0);
        assert_eq!(fixture.status().await?, "expired");
        Ok(())
    })
}

#[test]
#[cfg(unix)]
fn graceful_end_settles_a_waiting_call_whose_jobs_are_gone() -> anyhow::Result<()> {
    run(async |fixture| {
        let root = fixture.homes.user_home.join("checkout");
        tagged_repo(&root)?;
        register_checkout(&fixture, &root).await?;
        // A reaped child: its recorded job tree is provably empty.
        let mut gone = std::process::Command::new("/usr/bin/true").spawn()?;
        let gone_pid = gone.id();
        gone.wait()?;
        let call = |tree: Value| {
            json!({
                "root": root.canonicalize().expect("the fixture checkout"),
                "started_at": 1.0,
                "attributable": true,
                "overlapped": false,
                "dirty": {},
                "output_path": "/end-lane/output",
                "job_tree": tree,
            })
        };
        fixture
            .seed_variables(json!({"worktree_shell_calls": {
                "gone": call(json!({"groups": {gone_pid.to_string(): 1.0}, "sessions": {}})),
                "unproved": call(Value::Null),
            }}))
            .await?;
        fixture
            .sql(&format!(
                "UPDATE sessions SET terminal_context =
                     '{{\"parent_pid\": {}}}'::jsonb WHERE id = '{SESSION}'",
                std::os::unix::process::parent_id()
            ))
            .await?;
        let receipts =
            ShellReceiptOwner::new(Arc::clone(&fixture.pool), NoLedger, scope(), uuid(HUB));
        fixture
            .end_with(Ended::new("logout"), Some(&receipts))
            .await?;
        let calls = &fixture.variables().await?["worktree_shell_calls"];
        assert!(calls.get("gone").is_none(), "the stopped call is settled");
        assert!(
            calls.get("unproved").is_some(),
            "a call with no recorded job tree stays with its owner"
        );
        Ok(())
    })
}

#[test]
fn terminal_end_withdraws_only_the_epic_folder_variable() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture
            .seed_variables(json!({EPIC: "/end-lane/epic", "end_lane_kept": 2}))
            .await?;
        fixture.end(Ended::new("exit")).await?;
        assert_eq!(fixture.variables().await?, json!({"end_lane_kept": 2}));
        Ok(())
    })
}

#[test]
fn terminal_end_deletes_only_its_own_step_instances() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_steps().await?;
        fixture.end(Ended::new("exit")).await?;
        assert_eq!(fixture.steps(SESSION).await?, 0);
        assert_eq!(fixture.steps(OTHER).await?, 1);
        Ok(())
    })
}

#[test]
fn session_end_releases_only_its_own_planning_label() -> anyhow::Result<()> {
    run(async |fixture| {
        let kept = format!("interactive:planning-in-progress:{OTHER}");
        fixture
            .seed_task(json!([
                format!("interactive:planning-in-progress:{SESSION}"),
                kept,
                "end-lane"
            ]))
            .await?;
        fixture.end(Ended::new("exit")).await?;
        let labels = fixture
            .json("SELECT labels FROM tasks WHERE id = $1", TASK)
            .await?;
        assert_eq!(labels, json!([kept, "end-lane"]));
        Ok(())
    })
}

#[test]
fn terminal_end_releases_a_gobby_pane_and_leaves_it_live() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_pane().await?;
        fixture.end(Ended::new("exit")).await?;
        assert_eq!(fixture.pane().await?, json!(["live", null]));
        Ok(())
    })
}

#[test]
fn terminal_end_marks_an_agent_run_pane_exited() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture.seed_run().await?;
        fixture.seed_pane().await?;
        fixture
            .sql(&format!(
                "UPDATE terminals SET agent_run_id = '{RUN}' WHERE id = '{PANE}'"
            ))
            .await?;
        fixture
            .end(Ended {
                spawned: true,
                ..Ended::new("exit")
            })
            .await?;
        assert_eq!(fixture.pane().await?, json!(["exited", SESSION]));
        Ok(())
    })
}

#[test]
fn session_end_links_the_commits_made_since_it_started() -> anyhow::Result<()> {
    run(async |fixture| {
        let root = fixture.homes.user_home.join("checkout");
        tagged_repo(&root)?;
        register_checkout(&fixture, &root).await?;
        fixture.seed_task(json!([])).await?;
        let holders = fixture.pool_holders();
        fixture
            .end(Ended {
                cwd: Some(&root),
                ..Ended::new("exit")
            })
            .await?;
        // The link may run after the answer, as Python's worker does.
        fixture.links_end(holders).await?;
        let linked = fixture.commits().await?;
        assert_eq!(linked.as_array().map(Vec::len), Some(1));
        Ok(())
    })
}

async fn install_auto_link_read_probe(fixture: &Fixture, outage: bool) -> anyhow::Result<()> {
    // Sequences keep the observations even when the failing statement rolls back.
    fixture
        .sql(&format!(
            r#"BEGIN;
             SET LOCAL ROLE NONE;
             CREATE SEQUENCE end_link_start_reads;
             CREATE SEQUENCE end_link_job_reads;
             GRANT SELECT, USAGE ON SEQUENCE end_link_start_reads, end_link_job_reads
                 TO gobby_daemon_runtime;
             CREATE FUNCTION end_link_read_probe(session_id uuid) RETURNS boolean
                 LANGUAGE plpgsql AS $$
             DECLARE statement text := regexp_replace(btrim(current_query()), '[[:space:]]+', ' ', 'g');
             BEGIN
                 IF session_id <> '{SESSION}'::uuid THEN
                     RETURN true;
                 END IF;
                 IF statement = 'SELECT to_char(created_at AT TIME ZONE ''UTC'', ''YYYY-MM-DD"T"HH24:MI:SS.US"+00:00"'') FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3' THEN
                     PERFORM nextval('end_link_start_reads');
                     IF {outage} THEN
                         RAISE EXCEPTION 'session end auto-link start read failed';
                     END IF;
                 ELSIF statement = 'SELECT project_id::text, machine_id::text FROM sessions WHERE id::text = $1' THEN
                     PERFORM nextval('end_link_job_reads');
                 END IF;
                 RETURN true;
             END $$;
             ALTER TABLE sessions RENAME TO end_link_sessions;
             CREATE VIEW sessions AS SELECT * FROM end_link_sessions WHERE end_link_read_probe(id);
             GRANT SELECT, UPDATE ON sessions TO gobby_daemon_runtime;
             COMMIT"#,
        ))
        .await
}

#[test]
fn session_end_keeps_cleanup_when_auto_link_start_read_fails() -> anyhow::Result<()> {
    let mut responses = Vec::new();
    for outage in [false, true] {
        run(async |fixture| {
            let root = fixture.homes.user_home.join("checkout");
            tagged_repo(&root)?;
            register_checkout(&fixture, &root).await?;
            fixture.seed_task(json!([])).await?;
            fixture.seed_steps().await?;
            fixture.seed_pane().await?;
            fixture
                .seed_variables(json!({EPIC: "/end-lane/epic"}))
                .await?;
            install_auto_link_read_probe(&fixture, outage).await?;

            let response = fixture
                .end_with(
                    Ended {
                        cwd: Some(&root),
                        ..Ended::new("exit")
                    },
                    None,
                )
                .await?;
            responses.push(response);
            assert_eq!(fixture.status().await?, "expired");
            assert_eq!(fixture.variables().await?, json!({}));
            assert_eq!(fixture.steps(SESSION).await?, 0);
            assert_eq!(fixture.steps(OTHER).await?, 1);
            assert_eq!(fixture.pane().await?, json!(["live", null]));

            let linked = tokio::time::timeout(LINK_WAIT, async {
                let mut poll = tokio::time::interval(Duration::from_millis(10));
                loop {
                    poll.tick().await;
                    let commits = fixture.commits().await?;
                    if commits != json!([]) {
                        return Ok::<_, anyhow::Error>(commits);
                    }
                }
            })
            .await;
            let reads = fixture
                .pool
                .get()
                .await?
                .query_one(
                    "SELECT start.last_value, start.is_called, job.is_called
                     FROM end_link_start_reads AS start CROSS JOIN end_link_job_reads AS job",
                    &[],
                )
                .await?;
            assert_eq!(reads.try_get::<_, i64>(0)?, 1);
            assert!(reads.try_get::<_, bool>(1)?, "the scoped start query ran");
            assert_ne!(reads.try_get::<_, bool>(2)?, outage, "detached job entry");
            if outage {
                assert!(
                    linked.is_err(),
                    "the task stayed unlinked during the outage"
                );
            } else {
                let commits = linked.context("the auto-link job did not finish")??;
                let output = std::process::Command::new("/usr/bin/git")
                    .args(["rev-parse", "--short", "HEAD"])
                    .current_dir(&root)
                    .env_clear()
                    .output()?;
                anyhow::ensure!(output.status.success(), "could not read the fixture commit");
                let sha = std::str::from_utf8(&output.stdout)?.trim();
                assert_eq!(commits, json!([sha]));
            }
            Ok(())
        })?;
    }
    assert_eq!(responses[0], responses[1]);
    assert_eq!(responses[0].context_parts, responses[1].context_parts);
    Ok(())
}

/// Static E2. Two commits name the task; the older one predates the session.
#[test]
fn session_end_links_no_commit_older_than_the_session() -> anyhow::Result<()> {
    run(async |fixture| {
        let root = fixture.homes.user_home.join("checkout");
        std::fs::create_dir_all(&root)?;
        let old = format!(
            "{} +0000",
            (OffsetDateTime::now_utc() - Duration::from_secs(7_200)).unix_timestamp()
        );
        let git = |args: &[&str]| -> anyhow::Result<String> {
            let output = std::process::Command::new("/usr/bin/git")
                .args(args)
                .current_dir(&root)
                .env_clear()
                .envs([
                    ("PATH", "/usr/bin:/bin"),
                    ("GIT_CONFIG_NOSYSTEM", "1"),
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("GIT_AUTHOR_NAME", "Fixture"),
                    ("GIT_AUTHOR_EMAIL", "fixture@example.invalid"),
                    ("GIT_AUTHOR_DATE", old.as_str()),
                    ("GIT_COMMITTER_NAME", "Fixture"),
                    ("GIT_COMMITTER_EMAIL", "fixture@example.invalid"),
                    ("GIT_COMMITTER_DATE", old.as_str()),
                ])
                .output()?;
            anyhow::ensure!(output.status.success(), "fixture git {args:?} failed");
            Ok(String::from_utf8(output.stdout)?.trim().to_owned())
        };
        git(&["init", "-q", "-b", "trunk"])?;
        git(&[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "[end-lane-fixture-#7] before the session",
        ])?;
        let before = git(&["rev-parse", "HEAD"])?;
        tagged_repo(&root)?;
        let during = git(&["rev-parse", "HEAD"])?;
        anyhow::ensure!(before != during, "the fixture needs two commits");
        register_checkout(&fixture, &root).await?;
        fixture.seed_task(json!([])).await?;
        let holders = fixture.pool_holders();
        fixture
            .end(Ended {
                cwd: Some(&root),
                ..Ended::new("exit")
            })
            .await?;
        // Each commit is its own write, so an older one could follow until the task ends.
        fixture.links_end(holders).await?;
        let linked = fixture.commits().await?;
        let linked = linked.as_array().context("the linked commits")?;
        assert_eq!(linked.len(), 1, "{linked:?}");
        let sha = linked[0].as_str().context("a linked commit")?;
        assert!(during.starts_with(sha), "{sha} is not the session's commit");
        Ok(())
    })
}

#[test]
fn session_end_outside_the_project_links_nothing_and_still_ends() -> anyhow::Result<()> {
    run(async |fixture| {
        let root = fixture.homes.user_home.join("checkout");
        std::fs::create_dir_all(&root)?;
        register_checkout(&fixture, &root).await?;
        let outside = fixture.homes.user_home.join("outside");
        tagged_repo(&outside)?;
        fixture.seed_task(json!([])).await?;
        let holders = fixture.pool_holders();
        fixture
            .end(Ended {
                cwd: Some(&outside),
                ..Ended::new("exit")
            })
            .await?;
        assert_eq!(fixture.status().await?, "expired");
        fixture.links_end(holders).await?;
        assert_eq!(fixture.commits().await?, json!([]));
        Ok(())
    })
}

/// An in-process restart re-arms the pool under the next lease. A link task from before it keeps
/// the fence its end came in under, so only a link queued under the new lease is stored.
#[test]
fn a_link_task_from_before_a_restart_stores_nothing_under_the_next_lease() -> anyhow::Result<()> {
    run(async |fixture| {
        let root = fixture.homes.user_home.join("checkout");
        tagged_repo(&root)?;
        register_checkout(&fixture, &root).await?;
        fixture.seed_task(json!([])).await?;
        let link = async || {
            let owner = WakeBinding {
                session: uuid(SESSION),
                scope: scope(),
                source: "claude",
                external_id: "end-lane-live",
            };
            let cwd = root.to_str().context("a UTF-8 checkout path")?;
            fixture
                .lanes
                .end_services()
                .apply(owner, SessionEndStep::EnqueueAutoLink { cwd: Some(cwd) })
                .await
                .map_err(|error| anyhow::anyhow!("the link was refused: {error:?}"))
        };
        let before = fixture.pool.capture_fence();
        fixture
            .sql("UPDATE deployment_runtime SET fencing_epoch = 2")
            .await?;
        fixture.pool.rebind_fence(WriteFence::new(FENCE, 2));
        let holders = fixture.pool_holders();
        before.clone().scope(link()).await?;
        fixture.links_end(holders).await?;
        assert!(
            before.refused(),
            "the old link task never reached its first write"
        );
        assert_eq!(fixture.commits().await?, json!([]), "the old lease's link");
        link().await.context("control")?;
        fixture.links_end(holders).await?;
        assert_ne!(fixture.commits().await?, json!([]), "the control's link");
        Ok(())
    })
}

/// Git runs on this machine's checkouts only, so a session stored and admitted on another
/// machine queues no link. Python's worker links whatever session ends on its daemon.
#[test]
fn a_session_on_another_machine_queues_no_commit_link() -> anyhow::Result<()> {
    const ELSEWHERE: &str = "5e5d0000-0000-4000-8000-0000000000e2";
    run(async |fixture| {
        let root = fixture.homes.user_home.join("checkout");
        tagged_repo(&root)?;
        register_checkout(&fixture, &root).await?;
        fixture.seed_task(json!([])).await?;
        let link = async |machine: &str| {
            let owner = WakeBinding {
                session: uuid(SESSION),
                scope: HookMutationScope {
                    machine_id: uuid(machine),
                    ..scope()
                },
                source: "claude",
                external_id: "end-lane-live",
            };
            let cwd = root.to_str().context("a UTF-8 checkout path")?;
            fixture
                .lanes
                .end_services()
                .apply(owner, SessionEndStep::EnqueueAutoLink { cwd: Some(cwd) })
                .await
                .map_err(|error| anyhow::anyhow!("the link was refused: {error:?}"))
        };
        fixture
            .sql(&format!(
                "INSERT INTO machines (id, owner_user_id) VALUES ('{ELSEWHERE}', '{USER}');
                 UPDATE sessions SET machine_id = '{ELSEWHERE}' WHERE id = '{SESSION}'"
            ))
            .await?;
        let holders = fixture.pool_holders();
        link(ELSEWHERE).await?;
        fixture.links_end(holders).await?;
        assert_eq!(fixture.commits().await?, json!([]), "another machine");
        fixture
            .sql(&format!(
                "UPDATE sessions SET machine_id = '{HUB}' WHERE id = '{SESSION}'"
            ))
            .await?;
        link(HUB).await.context("control")?;
        fixture.links_end(holders).await?;
        assert_ne!(fixture.commits().await?, json!([]), "the control's link");
        Ok(())
    })
}

#[test]
fn a_failed_cleanup_step_does_not_stop_the_later_steps() -> anyhow::Result<()> {
    run(async |fixture| {
        let label = format!("interactive:planning-in-progress:{SESSION}");
        fixture.seed_task(json!([label])).await?;
        fixture.seed_pane().await?;
        fixture
            .seed_variables(json!({EPIC: "/end-lane/epic"}))
            .await?;
        // Only the database owner may create these. The role returns to the lane's at COMMIT.
        fixture
            .sql(
                "BEGIN;
                 SET LOCAL ROLE NONE;
                 CREATE FUNCTION end_lane_refuse() RETURNS trigger LANGUAGE plpgsql AS
                     $$ BEGIN RAISE EXCEPTION 'end lane fixture'; END $$;
                 CREATE TRIGGER end_lane_refuse BEFORE UPDATE ON tasks
                     FOR EACH ROW EXECUTE FUNCTION end_lane_refuse();
                 COMMIT",
            )
            .await?;
        let refused = fixture
            .sql(&format!(
                "UPDATE tasks SET labels = '[]'::jsonb WHERE id = '{TASK}'"
            ))
            .await
            .expect_err("the trigger refuses the lane's role");
        assert!(format!("{refused:?}").contains("end lane fixture"));
        fixture.end(Ended::new("exit")).await?;
        let labels = fixture
            .json("SELECT labels FROM tasks WHERE id = $1", TASK)
            .await?;
        assert_eq!(labels, json!([label]), "the label release failed");
        assert_eq!(fixture.variables().await?, json!({}));
        assert_eq!(fixture.status().await?, "expired");
        assert_eq!(fixture.pane().await?, json!(["live", null]));
        Ok(())
    })
}

#[test]
fn session_end_unregisters_only_the_ended_session() -> anyhow::Result<()> {
    run(async |fixture| {
        let processor = fixture
            .lanes
            .processor()
            .context("the end lane's processor")?;
        let other = fixture.homes.transcript.with_file_name("other.jsonl");
        std::fs::write(&other, record("user", "other", "Another live session"))?;
        for (session, path) in [(SESSION, &fixture.homes.transcript), (OTHER, &other)] {
            processor
                .register(uuid(session), path, "claude")
                .await
                .map_err(|error| anyhow::anyhow!("register {session}: {error:?}"))?;
            assert!(processor.state(uuid(session)).is_some());
        }
        fixture.end(Ended::new("exit")).await?;
        assert!(processor.state(uuid(SESSION)).is_none());
        assert!(processor.state(uuid(OTHER)).is_some());
        Ok(())
    })
}

#[test]
fn attested_turns_reads_the_stored_turn_generation() -> anyhow::Result<()> {
    run(async |fixture| {
        fixture
            .sql(&format!(
                "INSERT INTO attention_states (entry_id, session_id, attention_id, payload)
                 VALUES ('session:{SESSION}', '{SESSION}', 'end-lane',
                     '{{\"turn_lifecycle\": {{\"generation\": 8}}}}'::jsonb)"
            ))
            .await?;
        let binding = |session: &str, external_id| WakeBinding {
            session: uuid(session),
            scope: scope(),
            source: "claude",
            external_id,
        };
        let services = fixture.lanes.end_services();
        let turns = async |owner| {
            services
                .attested_turns(owner)
                .await
                .map_err(|error| anyhow::anyhow!("attested turns: {error:?}"))
        };
        assert_eq!(turns(binding(SESSION, "end-lane-live")).await?, 8);
        assert_eq!(turns(binding(OTHER, "end-lane-other")).await?, 0);
        Ok(())
    })
}

/// Security condition 4, a retained guard: the trusted roots confine every transcript read.
#[test]
fn processor_reads_no_transcript_outside_the_user_home() -> anyhow::Result<()> {
    run(async |fixture| {
        const PRIVATE: &str = "outside-transcript-text-5e5d";
        let outside = fixture.homes.home.join("outside.jsonl");
        std::fs::write(&outside, record("user", "history", PRIVATE))?;
        let mut worker = worker(None)?;
        let processor = processor_with(
            &handles(Arc::clone(&fixture.pool), &fixture.homes),
            worker.ops.clone(),
        )
        .context("the end lane builds the processor")?;
        // Refusing at registration or at the read are both a refusal.
        let _ = processor.register(uuid(SESSION), &outside, "claude").await;
        append(&outside, &record("assistant", "live", PRIVATE))?;
        append(&outside, &record("user", "live-question", PRIVATE))?;
        for _ in 0..2 {
            let _ = processor.process(uuid(SESSION), false).await;
        }
        let seen = worker.take();
        assert!(
            !ops(&seen).contains(&super::MIRROR),
            "nothing outside the roots is mirrored"
        );
        assert!(!json!(seen).to_string().contains(PRIVATE));
        Ok(())
    })
}

#[test]
fn session_end_stops_only_the_ended_sessions_speech() -> anyhow::Result<()> {
    run(async |mut fixture| {
        let speech = EndlessSpeech::new();
        let mut handles = handles(Arc::clone(&fixture.pool), &fixture.homes);
        handles.attached_speech = Some(Arc::clone(&speech.voice));
        fixture.lanes = Lanes::build(handles, None);
        for (connection, session) in [(1, SESSION), (2, OTHER)] {
            speech.listen(connection, session).await;
            let voice = Arc::clone(&speech.voice);
            tokio::spawn(async move { voice.speak_final_reply(session, "reply", "Done.").await });
        }
        speech.wait_spoken(2).await?;
        fixture.end(Ended::new("exit")).await?;
        speech.wait_ended(1).await?;
        assert_eq!(speech.ended(), [(SESSION.to_owned(), "Done.".to_owned())]);
        Ok(())
    })
}
