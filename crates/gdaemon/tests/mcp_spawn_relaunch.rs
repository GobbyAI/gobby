//! The native relaunch of parked runs, over the synthetic host effects.
//!
//! Every parked run is a native spawn that the restart reconciliation parked. The recorded
//! Python cases are in `tests/contracts/agents_completion/cases/relaunch.json`. Its case of a
//! successor's first hook belongs to the ingress finalizer.

use std::sync::atomic::Ordering;

#[cfg(unix)]
use gobby_agents::hourly_isolation::{Step as Isolation, run as run_isolation};
use gobby_agents::runs::{relaunch as transitions, restart};
use gobby_agents::spawn_resume_metadata::record_provider_native_session;
use gobby_daemon::agent_spawn::Relaunch;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::{
    Terminal, exit_run_terminal_in, get_for_update, promote_live_in,
};
use gobby_terminals::write::verified_submit::{
    ComposerProbe, ComposerState, VerifiedSubmitOutcome, VerifiedSubmitRequest, VerifiedWrite,
    VerifiedWriteGuard, reserve_launch_prompt_in,
};
use gobby_terminals::write::{
    BoxFuture, Coordinator, Delivery, Runtime, Runtimes, Step, WriteFailure,
};
use tokio::task::JoinHandle;

#[cfg(unix)]
use super::checkout_admission::{ExpiryFixture, git};
use super::endpoints::{OWN_BASE, OWN_KEY, SELECTOR, answering, arguments, define, served, uses};
use super::*;

#[path = "mcp_spawn_parked_step.rs"]
mod parked_step;

const RECORDED: &str =
    include_str!("../../../tests/contracts/agents_completion/cases/relaunch.json");
const THREAD: &str = "synthetic-thread";
const FAILURE_COUNT: &str = "daemon_stop_resume_failure_count";

type Outcome = std::result::Result<Relaunch, gobby_daemon::agent_spawn::SpawnError>;

fn recorded(id: &str) -> Result<Value> {
    let cases: Value = serde_json::from_str(RECORDED)?;
    let case = cases["cases"]
        .as_array()
        .and_then(|cases| cases.iter().find(|case| case["id"] == id));
    Ok(case
        .unwrap_or_else(|| panic!("no recorded case {id}"))
        .clone())
}

pub(super) struct Parked {
    pub(super) run: Uuid,
    pub(super) child: Uuid,
}

/// Spawn, end the terminal and park, each through the product's own write.
pub(super) async fn park(pool: &Pool, registry: &ToolRegistry, args: Value) -> Result<Parked> {
    let answer = call(registry, PARENT, args).await?;
    anyhow::ensure!(answer["success"] == true, "fixture spawn: {answer}");
    let run = read_id(&answer, "run_id");
    let child = read_id(&answer, "child_session_id");
    wait_for_status(pool, run, "running").await?;
    record_provider_native_session(pool, run, MACHINE.parse()?, child, THREAD).await?;
    exit_terminal(pool, run).await?;
    let sink: StatusSink = Arc::new(|_| {});
    let parked = restart::reconcile(pool, MACHINE.parse()?, &sink, Some(&[run]), &[]).await?;
    anyhow::ensure!(parked == 1, "the fixture run was not parked");
    pool.get()
        .await?
        .execute(
            "INSERT INTO completion_subscribers (completion_id, session_id)
             SELECT $1, $2::text::uuid WHERE NOT EXISTS (SELECT 1 FROM completion_subscribers
                 WHERE completion_id = $1 AND session_id = $2::text::uuid)",
            &[&run, &PARENT],
        )
        .await?;
    Ok(Parked { run, child })
}

pub(super) async fn terminal_of(pool: &Pool, run: Uuid) -> Result<Uuid> {
    let client = pool.get().await?;
    let row = client
        .query_one("SELECT id FROM terminals WHERE agent_run_id = $1", &[&run])
        .await?;
    Ok(row.get(0))
}

async fn exit_terminal(pool: &Pool, run: Uuid) -> Result<()> {
    let terminal = terminal_of(pool, run).await?;
    let changed = pool
        .transaction(None, async |tx| {
            exit_run_terminal_in(tx, terminal, &[])
                .await
                .map_err(anyhow::Error::from)
        })
        .await?;
    anyhow::ensure!(changed, "the fixture terminal did not exit");
    Ok(())
}

pub(super) async fn promote_terminal(pool: &Pool, run: Uuid) -> Result<()> {
    let terminal = terminal_of(pool, run).await?;
    let id = terminal.to_string();
    let key = format!("native:fixture-epoch:{id}");
    let changed = pool
        .transaction(None, async |tx| {
            promote_live_in(tx, terminal, &id, &key, "fixture-epoch")
                .await
                .map_err(anyhow::Error::from)
        })
        .await?;
    anyhow::ensure!(changed, "the fixture terminal did not become live");
    Ok(())
}

/// An empty composer whose paste never reports back.
struct UnconfirmedPaste;

impl Runtime for UnconfirmedPaste {
    fn write<'a>(
        &'a self,
        _: &'a Terminal,
        _: &'a Step,
    ) -> BoxFuture<'a, std::result::Result<Delivery, WriteFailure>> {
        Box::pin(async {
            Ok(Delivery::Uncertain {
                detail: "the fixture paste reported nothing".into(),
            })
        })
    }
}

impl ComposerProbe for UnconfirmedPaste {
    fn read<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, ComposerState> {
        Box::pin(async { ComposerState::Empty })
    }
}

impl VerifiedWriteGuard for UnconfirmedPaste {
    fn allows<'a>(&'a self, _: &'a Terminal, _: VerifiedWrite) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }
}

/// Reserve and paste the launch prompt of a run in its prompt phase, through the product's
/// own writes. The paste stays unconfirmed.
async fn paste_launch_prompt(pool: &Arc<Pool>, run: Uuid) -> Result<()> {
    let terminal = terminal_of(pool, run).await?;
    let key = format!("launch:{run}");
    pool.transaction(None, async |tx| {
        let row = get_for_update(tx, terminal)
            .await?
            .ok_or_else(|| anyhow::anyhow!("the fixture terminal is missing"))?;
        reserve_launch_prompt_in(tx, &row, &key).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await?;
    let (leases, _events) = Registry::new(16);
    let coordinator = Coordinator::new(
        Arc::clone(pool),
        Arc::new(leases),
        Runtimes {
            native: Some(Arc::new(UnconfirmedPaste)),
        },
    );
    let outcome = coordinator
        .lock_verified_submit(terminal)
        .await
        .submit_launch_prompt(
            VerifiedSubmitRequest {
                terminal_id: terminal,
                action_key: key.clone(),
                idempotency_key: key,
                text: FIXTURE_PROMPT.to_owned(),
            },
            &UnconfirmedPaste,
            &UnconfirmedPaste,
        )
        .await?;
    anyhow::ensure!(
        matches!(outcome, VerifiedSubmitOutcome::Unverified),
        "the fixture paste was confirmed"
    );
    Ok(())
}

/// The host of the next daemon, with its own effects.
fn next_host(pool: &Arc<Pool>, io: FakeIo) -> Result<(Arc<SpawnHost>, Arc<FakeIo>)> {
    let io = Arc::new(io);
    Ok((test_host(pool, &io)?, io))
}

pub(super) fn effects(io: &FakeIo) -> Vec<(&'static str, Uuid)> {
    io.effects.lock().unwrap().clone()
}

fn launches(io: &FakeIo) -> usize {
    io.hub.load(Ordering::SeqCst)
}

pub(super) fn started(outcome: Outcome) -> Uuid {
    match outcome {
        Ok(Relaunch::Started { run }) => run,
        other => panic!("the run was not relaunched: {other:?}"),
    }
}

fn in_doubt(outcome: Outcome) -> Uuid {
    match outcome {
        Ok(Relaunch::InDoubt { run }) => run,
        other => panic!("the launch was not reported as in doubt: {other:?}"),
    }
}

/// The successor of a refused relaunch that had created one.
fn refused(outcome: Outcome, expected: &str) -> Uuid {
    match outcome {
        Ok(Relaunch::Refused {
            run: Some(run),
            error,
        }) => {
            assert_eq!(error, expected);
            run
        }
        other => panic!("no refused successor: {other:?}"),
    }
}

async fn json_of(pool: &Pool, query: &str, id: Uuid) -> Result<Value> {
    let client = pool.get().await?;
    let row = client.query_opt(query, &[&id]).await?;
    Ok(row.map_or(Value::Null, |row| row.get(0)))
}

async fn run_row(pool: &Pool, run: Uuid) -> Result<Value> {
    json_of(
        pool,
        "SELECT to_jsonb(r) FROM agent_runs r WHERE id = $1",
        run,
    )
    .await
}

async fn session_row(pool: &Pool, session: Uuid) -> Result<Value> {
    json_of(
        pool,
        "SELECT to_jsonb(s) FROM sessions s WHERE id = $1",
        session,
    )
    .await
}

async fn waiters(pool: &Pool, run: Uuid) -> Result<Value> {
    json_of(
        pool,
        "SELECT COALESCE(jsonb_agg(session_id), '[]') FROM completion_subscribers
         WHERE completion_id = $1",
        run,
    )
    .await
}

/// The parent's recovery messages about one session: content and decoded metadata.
async fn recoveries(pool: &Pool, child: Uuid) -> Result<Value> {
    json_of(
        pool,
        "SELECT COALESCE(jsonb_agg(jsonb_build_object('content', content, 'to', to_session,
                'metadata', metadata_json::jsonb) ORDER BY sent_at, id), '[]')
         FROM inter_session_messages
         WHERE from_session = $1 AND message_type = 'agent_recovery'",
        child,
    )
    .await
}

/// Every stored run, session, waiter, lease and terminal.
async fn stored(pool: &Pool) -> Result<Value> {
    let client = pool.get().await?;
    let row = client
        .query_one(
            "SELECT jsonb_build_object(
                'runs', (SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM agent_runs r),
                'sessions', (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.id) FROM sessions s),
                'waiters', (SELECT jsonb_agg(to_jsonb(w) ORDER BY w.completion_id, w.session_id)
                            FROM completion_subscribers w),
                'leases', (SELECT jsonb_agg(to_jsonb(m) ORDER BY m.task_id)
                           FROM task_dispatch_mutex m),
                'terminals', (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.id) FROM terminals t))",
            &[],
        )
        .await?;
    Ok(row.get(0))
}

/// Merge keys no product function writes outside the relaunch itself.
async fn patch(pool: &Pool, run: Uuid, metadata: &Value) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json || $2
             WHERE id = $1",
            &[&run, metadata],
        )
        .await?;
    Ok(())
}

async fn successors(pool: &Pool, original: Uuid) -> Result<Vec<Uuid>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT id FROM agent_runs WHERE resume_metadata_json ->> 'resumed_from_run_id' = $1
             ORDER BY created_at, id",
            &[&original.to_string()],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// The original is parked again exactly as before: it owns the session and its waiters.
async fn assert_restored(pool: &Pool, original: &Parked) -> Result<()> {
    let run = run_row(pool, original.run).await?;
    assert_eq!(run["status"], "cancelled");
    assert_eq!(run["terminal_reason"], "daemon_stop");
    let metadata = &run["resume_metadata_json"];
    assert_eq!(metadata["daemon_stop_resume_consumed_at"], Value::Null);
    let session = session_row(pool, original.child).await?;
    assert_eq!(session["agent_run_id"], json!(original.run));
    assert_eq!(waiters(pool, original.run).await?, json!([PARENT]));
    assert_eq!(successors(pool, original.run).await?, Vec::<Uuid>::new());
    Ok(())
}

/// Stop the daemon where the paused effect stands: its task ends there.
async fn stop_at(pause: &Pause, mut task: JoinHandle<Outcome>) {
    tokio::select! {
        () = pause.entered.notified() => {}
        ended = &mut task => panic!("the relaunch ended before the daemon stop: {ended:?}"),
    }
    task.abort();
    let _ = task.await;
}

fn spawn_relaunch(host: &Arc<SpawnHost>, original: Uuid) -> JoinHandle<Outcome> {
    let host = Arc::clone(host);
    tokio::spawn(async move { host.relaunch(original).await })
}

/// A daemon that parks one run, for tests that need no other host.
fn relaunch_fixture(
    test: impl AsyncFnOnce(&Arc<Pool>, &ToolRegistry, &TestSpawnBinding) -> Result<()>,
) -> Result<()> {
    fixture_with_binding(FakeIo::default(), async |pool, registry, _, binding, _| {
        test(pool, registry, binding).await
    })
}

#[test]
fn a_relaunch_hands_the_session_and_waiters_to_its_successor() -> Result<()> {
    let expected = recorded("relaunch-finalizes-the-successor-and-moves-its-subscribers")?;
    let rows = &expected["expect"]["rows"];
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let (host, io) = next_host(pool, FakeIo::default())?;
        let run = started(host.relaunch(original.run).await);

        let old = run_row(pool, original.run).await?;
        let new = run_row(pool, run).await?;
        for (stored, recorded) in [&old, &new]
            .into_iter()
            .zip([&rows["agent_runs"][0], &rows["agent_runs"][1]])
        {
            for field in ["status", "terminal_reason", "error"] {
                assert_eq!(stored[field], recorded[field], "{field}");
            }
        }
        assert_eq!(
            old["resume_metadata_json"]["daemon_stop_resume_consumed_by_run_id"],
            json!(run)
        );
        let metadata = &new["resume_metadata_json"];
        assert_eq!(metadata["daemon_stop_resume_phase"], "finalized");
        assert_eq!(metadata["resumed_from_run_id"], json!(original.run));
        assert_eq!(metadata["provider_native_session_id"], THREAD);
        assert_eq!(metadata["initial_variables"]["daemon_stop_resume"], true);
        assert_eq!(
            metadata["initial_variables"]["resumed_from_agent_run_id"],
            json!(original.run)
        );
        assert_eq!(metadata["reconciliation_pending"], Value::Null);
        assert_eq!(metadata["native_spawn_phase"], Value::Null);

        let session = session_row(pool, original.child).await?;
        assert_eq!(session["agent_run_id"], json!(run));
        assert_eq!(session["status"], rows["sessions"][1]["status"]);
        assert_eq!(waiters(pool, original.run).await?, json!([]));
        assert_eq!(waiters(pool, run).await?, json!([PARENT]));
        assert_eq!(new["terminal_id"], json!(terminal_of(pool, run).await?));

        let message = &rows["inter_session_messages"][0];
        let named = |text: &Value| {
            text.as_str()
                .expect("recorded text")
                .replace("@uuid:1@", &run.to_string())
                .replace("@session:child@", &original.child.to_string())
        };
        assert_eq!(
            recoveries(pool, original.child).await?,
            json!([{
                "content": named(&message["content"]),
                "to": PARENT,
                "metadata": serde_json::from_str::<Value>(&named(&message["metadata"]))?,
            }])
        );

        // The original's credential ends before the successor's is made.
        assert_eq!(
            effects(&io),
            [("revoke", original.run), ("prepare", run), ("launch", run)]
        );
        let (thread, prompt) = io.prepared_resume.lock().unwrap().clone().expect("plan");
        assert_eq!(thread.as_deref(), Some(THREAD));
        assert!(
            prompt.starts_with("Continue the interrupted task after the Gobby daemon stopped.")
        );
        assert!(!prompt.contains(FIXTURE_PROMPT));
        Ok(())
    })
}

#[test]
fn a_run_without_its_definition_is_refused_before_a_successor() -> Result<()> {
    let expected = recorded("relaunch-unresolved-definition-is-refused-before-a-successor")?;
    let error = expected["expect"]["result"]["error"]
        .as_str()
        .expect("recorded error")
        .replace("synthetic-missing-agent", "synthetic-open-recipient");
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        pool.get()
            .await?
            .execute(
                "DELETE FROM agent_definitions WHERE name = 'synthetic-open-recipient'",
                &[],
            )
            .await?;
        let (host, io) = next_host(pool, FakeIo::default())?;
        assert_eq!(
            host.relaunch(original.run).await?,
            Relaunch::Refused {
                run: None,
                error: error.clone()
            }
        );
        assert_restored(pool, &original).await?;
        let run = run_row(pool, original.run).await?;
        assert_eq!(run["error"], json!(error));
        assert!(run["resume_metadata_json"]["daemon_stop_orphan_reap_requested_at"].is_string());
        assert!(effects(&io).is_empty());
        Ok(())
    })
}

#[test]
fn a_refusal_before_the_successor_writes_nothing() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let metadata = run_row(pool, original.run).await?["resume_metadata_json"].clone();
        let (host, io) = next_host(pool, FakeIo::default())?;
        for (change, expected) in [
            (
                json!({"external_write_grant": {
                    "requested_roots": ["relative"], "canonical_roots": ["relative"],
                    "reason": "Synthetic"
                }}),
                "resume_external_write_grant_invalid:",
            ),
            (
                json!({"provider": "synthetic-provider"}),
                "resume_unsupported_provider:synthetic-provider",
            ),
            (
                json!({"provider": "codex", "provider_native_session_id": null}),
                "provider_native_session_id_missing",
            ),
            (
                json!({"cwd": null, "workspace_path": null}),
                "resume_metadata_incomplete",
            ),
            (json!({"project_id": null}), "resume_metadata_incomplete"),
            (json!({"cwd": "relative"}), "resume_cwd_not_absolute"),
        ] {
            patch(pool, original.run, &change).await?;
            let before = stored(pool).await?;
            match host.relaunch(original.run).await? {
                Relaunch::Refused { run: None, error } => {
                    assert!(error.starts_with(expected), "{change}: {error:?}");
                }
                other => panic!("{change}: {other:?}"),
            }
            assert_eq!(stored(pool).await?, before, "{change}");
            patch(pool, original.run, &json!({"external_write_grant": null})).await?;
            patch(pool, original.run, &metadata).await?;
        }
        assert!(effects(&io).is_empty());
        Ok(())
    })
}

/// A daemon that parks one run on a generation endpoint.
fn endpoint_fixture(test: impl AsyncFnOnce(&Arc<Pool>, &Parked) -> Result<()>) -> Result<()> {
    let mut first = served();
    first.launch.sandbox_host = Some("first.example.test".into());
    fixture_with_binding(answering(first), async |pool, registry, _, _, _| {
        let original = park(pool, registry, arguments(SELECTOR)).await?;
        test(pool, &original).await
    })
}

#[test]
fn a_relaunch_prepares_its_endpoint_again() -> Result<()> {
    const BASE: &str = "https://moved.example.test/v1";
    const KEY: &str = "synthetic-replaced-key";
    endpoint_fixture(async |pool, original| {
        let mut moved = served();
        moved.launch.model = "reloaded".into();
        moved.launch.api_base = Some(BASE.into());
        moved.launch.api_token = Some(KEY.into());
        moved.launch.sandbox_host = Some("moved.example.test".into());
        moved.launch.is_local = false;
        moved.local_context = None;
        let (host, io) = next_host(pool, answering(moved))?;
        let run = started(host.relaunch(original.run).await);

        assert_eq!(
            *io.endpoint_requests.lock().unwrap(),
            [(MACHINE.parse()?, "droid".to_owned(), SELECTOR.to_owned())]
        );
        let payload = io.payloads.lock().unwrap().last().cloned();
        let payload = payload.expect("a launch payload");
        assert_eq!(payload.model.as_deref(), Some("reloaded"));
        uses(&payload, Some(BASE), Some(KEY));
        let allowed = &payload.sandbox.allowed_domains;
        assert!(allowed.contains(&"moved.example.test".to_owned()));
        assert!(!allowed.contains(&"first.example.test".to_owned()));

        let row = run_row(pool, run).await?;
        assert_eq!(row["model"], "reloaded");
        assert_eq!(row["is_local"], false);
        let metadata = &row["resume_metadata_json"];
        assert_eq!(metadata["model"], SELECTOR);
        // The first launch's observation is not inherited.
        for key in ["_local_context_route", "_local_context_observation"] {
            assert_eq!(
                metadata["initial_variables"].get(key),
                Some(&Value::Null),
                "{key}"
            );
        }
        assert!(!stored(pool).await?.to_string().contains(KEY));
        Ok(())
    })
}

#[test]
fn a_refused_endpoint_leaves_the_run_parked() -> Result<()> {
    endpoint_fixture(async |pool, original| {
        let (host, io) = next_host(
            pool,
            FakeIo {
                endpoint: Mutex::new(Some(Err("The endpoint is refused"))),
                ..FakeIo::default()
            },
        )?;
        let before = stored(pool).await?;
        assert_eq!(
            host.relaunch(original.run).await?,
            Relaunch::Refused {
                run: None,
                error: "The endpoint is refused".into()
            }
        );
        assert_eq!(stored(pool).await?, before);
        assert!(effects(&io).is_empty());
        Ok(())
    })
}

/// Relaunch, change something while the endpoint is prepared, and let the relaunch go on.
async fn relaunch_during(
    pool: &Arc<Pool>,
    original: &Parked,
    change: impl AsyncFnOnce() -> Result<()>,
) -> Result<(Outcome, Arc<FakeIo>)> {
    let pause = Arc::new(Pause::default());
    let mut io = answering(served());
    io.endpoint_pause = Some(Arc::clone(&pause));
    let (host, io) = next_host(pool, io)?;
    let mut task = spawn_relaunch(&host, original.run);
    tokio::select! {
        () = pause.entered.notified() => {}
        ended = &mut task => panic!("the endpoint was never prepared: {ended:?}"),
    }
    change().await?;
    pause.release.notify_one();
    Ok((task.await?, io))
}

#[test]
fn a_daemon_replaced_while_the_endpoint_loads_changes_nothing() -> Result<()> {
    endpoint_fixture(async |pool, original| {
        let before = stored(pool).await?;
        let (outcome, io) =
            relaunch_during(pool, original, async || store_epoch(pool, 2).await).await?;
        assert!(
            matches!(
                outcome,
                Err(gobby_daemon::agent_spawn::SpawnError::Unavailable)
            ),
            "{outcome:?}"
        );
        assert!(effects(&io).is_empty());
        assert_eq!(stored(pool).await?, before);
        Ok(())
    })
}

#[test]
fn a_definition_disabled_while_the_endpoint_loads_refuses_the_relaunch() -> Result<()> {
    endpoint_fixture(async |pool, original| {
        let (outcome, io) = relaunch_during(pool, original, async || {
            let changed = pool
                .get()
                .await?
                .execute(
                    "UPDATE agent_definitions SET enabled = false
                     WHERE name = 'synthetic-open-recipient'",
                    &[],
                )
                .await?;
            anyhow::ensure!(changed == 1, "the fixture definition is missing");
            Ok(())
        })
        .await?;
        assert_eq!(
            outcome?,
            Relaunch::Refused {
                run: None,
                error: "resume_agent_definition_unavailable:synthetic-open-recipient".into()
            }
        );
        assert_restored(pool, original).await?;
        assert!(effects(&io).is_empty());
        Ok(())
    })
}

/// A daemon that parks one run whose definition names its own address and key.
fn own_address_fixture(test: impl AsyncFnOnce(&Arc<Pool>, &Parked) -> Result<()>) -> Result<()> {
    fixture_with_binding(FakeIo::default(), async |pool, registry, _, _, _| {
        define(pool, json!({"api_base": OWN_BASE, "api_token": OWN_KEY})).await?;
        let original = park(pool, registry, arguments("plain-model")).await?;
        test(pool, &original).await
    })
}

#[test]
fn a_relaunch_uses_the_address_and_key_its_definition_names_now() -> Result<()> {
    const MOVED: &str = "https://moved.example.test/v1";
    const KEY: &str = "synthetic-replaced-key";
    own_address_fixture(async |pool, original| {
        let own = json!({"api_base": MOVED, "api_token": "$secret:fixture_key"});
        define(pool, own).await?;
        let (host, io) = next_host(
            pool,
            FakeIo {
                secret: Some(("fixture_key", KEY)),
                ..FakeIo::default()
            },
        )?;
        started(host.relaunch(original.run).await);
        let payload = io.payloads.lock().unwrap().last().cloned();
        uses(&payload.expect("a launch payload"), Some(MOVED), Some(KEY));
        assert!(!stored(pool).await?.to_string().contains(KEY));
        Ok(())
    })
}

#[test]
fn a_relaunch_refuses_a_definition_whose_key_it_may_not_or_cannot_read() -> Result<()> {
    own_address_fixture(async |pool, original| {
        for (token, error) in [
            (
                "${DATABASE_URL}",
                "An agent definition cannot use the daemon's own credentials",
            ),
            (
                "$secret:absent",
                "The secret that the agent definition's api_token names is unavailable",
            ),
        ] {
            define(pool, json!({"api_token": token})).await?;
            let (host, io) = next_host(pool, FakeIo::default())?;
            let before = stored(pool).await?;
            assert_eq!(
                host.relaunch(original.run).await?,
                Relaunch::Refused {
                    run: None,
                    error: error.into()
                }
            );
            assert_eq!(stored(pool).await?, before);
            assert!(effects(&io).is_empty());
        }
        Ok(())
    })
}

#[test]
fn a_failed_preparation_rolls_the_successor_back() -> Result<()> {
    let expected = recorded("relaunch-failed-sandbox-launch-rolls-back-the-successor")?;
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let status = session_row(pool, original.child).await?["status"].clone();
        let (host, io) = next_host(
            pool,
            FakeIo {
                prepare_refuses: true,
                ..FakeIo::default()
            },
        )?;
        // Python appends the error's class and text here. The native text is fixed.
        let successor = refused(
            host.relaunch(original.run).await,
            "resume_sandbox_failed_closed",
        );
        assert_restored(pool, &original).await?;
        assert_eq!(run_row(pool, successor).await?, Value::Null);
        assert_eq!(session_row(pool, original.child).await?["status"], status);
        let run = run_row(pool, original.run).await?;
        for field in ["status", "terminal_reason", "error"] {
            assert_eq!(
                run[field], expected["expect"]["rows"]["agent_runs"][0][field],
                "{field}"
            );
        }
        assert_eq!(
            effects(&io),
            [
                ("revoke", original.run),
                ("prepare", successor),
                ("revoke", successor)
            ]
        );
        Ok(())
    })
}

#[test]
fn a_refused_placement_parks_the_successor() -> Result<()> {
    let expected = recorded("relaunch-refused-placement-parks-the-successor")?;
    let rows = &expected["expect"]["rows"];
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let placement = &expected["input"]["parked"][0]["metadata"];
        patch(pool, original.run, placement).await?;
        let (host, io) = next_host(pool, FakeIo::default())?;
        let successor = refused(
            host.relaunch(original.run).await,
            expected["expect"]["result"]["error"]
                .as_str()
                .expect("recorded error"),
        );
        let run = run_row(pool, successor).await?;
        for field in ["status", "terminal_reason", "error"] {
            assert_eq!(run[field], rows["agent_runs"][1][field], "{field}");
        }
        let metadata = &run["resume_metadata_json"];
        assert_eq!(metadata["daemon_stop_resume_phase"], "finalized");
        assert_eq!(metadata["placement"], placement["placement"]);
        let session = session_row(pool, original.child).await?;
        assert_eq!(session["agent_run_id"], json!(successor));
        assert_eq!(session["status"], rows["sessions"][1]["status"]);
        assert_eq!(waiters(pool, successor).await?, json!([PARENT]));
        assert_eq!(launches(&io), 0);
        assert_eq!(effects(&io).last(), Some(&("revoke", successor)));
        Ok(())
    })
}

#[test]
fn a_launch_needs_the_original_credential_revoked() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let (host, io) = next_host(
            pool,
            FakeIo {
                revoke_unavailable: true,
                ..FakeIo::default()
            },
        )?;
        let outcome = host.relaunch(original.run).await;
        assert!(
            io.revoke_needs_retry.load(Ordering::SeqCst),
            "the original's credential was not revoked first: {outcome:?}"
        );
        assert!(!matches!(outcome, Ok(Relaunch::Started { .. })));
        assert!(effects(&io).is_empty());
        assert_restored(pool, &original).await
    })
}

#[test]
fn a_successor_stays_until_its_credential_is_revoked() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let (host, _) = next_host(
            pool,
            FakeIo {
                prepare_refuses: true,
                revoke_only: Mutex::new(Some(original.run)),
                ..FakeIo::default()
            },
        )?;
        let outcome = host.relaunch(original.run).await;
        let left = successors(pool, original.run).await?;
        assert_eq!(
            left.len(),
            1,
            "the unrevoked successor is gone: {outcome:?}"
        );
        assert_eq!(
            run_row(pool, left[0]).await?["resume_metadata_json"]["daemon_stop_resume_phase"],
            "prepared"
        );

        let (next, io) = next_host(pool, FakeIo::default())?;
        assert_eq!(next.settle_relaunches().await?, 1);
        assert_eq!(effects(&io), [("revoke", left[0])]);
        assert_restored(pool, &original).await
    })
}

#[test]
fn two_relaunches_of_one_run_launch_once() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let (one, first) = next_host(pool, FakeIo::default())?;
        let (two, second) = next_host(pool, FakeIo::default())?;
        let (left, right) = tokio::join!(one.relaunch(original.run), two.relaunch(original.run));
        let runs: Vec<Uuid> = [&left, &right]
            .into_iter()
            .filter_map(|outcome| match outcome {
                Ok(Relaunch::Started { run }) => Some(*run),
                _ => None,
            })
            .collect();
        assert_eq!(runs.len(), 1, "{left:?} {right:?}");
        assert_eq!(launches(&first) + launches(&second), 1);
        assert_eq!(successors(pool, original.run).await?, runs);
        let session = session_row(pool, original.child).await?;
        assert_eq!(session["agent_run_id"], json!(runs[0]));
        Ok(())
    })
}

/// The change lands after the first checks, while the relaunch waits for the original's row.
async fn relaunch_behind(
    pool: &Arc<Pool>,
    host: &Arc<SpawnHost>,
    original: Uuid,
    change: impl AsyncFnOnce(&gobby_core::postgres_pool::Transaction<'_>) -> Result<()>,
) -> Result<Outcome> {
    let task = pool
        .transaction(None, async |tx| {
            tx.query_one(
                "SELECT id FROM agent_runs WHERE id = $1 FOR UPDATE",
                &[&original],
            )
            .await?;
            let task = spawn_relaunch(host, original);
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    // pg_stat_activity would stay as first read in this transaction, without a
                    // connection the relaunch opens later.
                    let blocked: bool = tx
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                             AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                            &[],
                        )
                        .await?
                        .get(0);
                    if blocked || task.is_finished() {
                        break Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await??;
            assert!(
                !task.is_finished(),
                "the relaunch did not lock the original before its write"
            );
            change(tx).await?;
            Ok::<_, anyhow::Error>(task)
        })
        .await?;
    Ok(task.await?)
}

#[test]
fn a_grant_that_changes_before_the_successor_is_refused() -> Result<()> {
    refuses_a_changed_grant(|root| {
        let moved = root.with_file_name("moved");
        std::fs::rename(root, &moved)?;
        std::os::unix::fs::symlink(&moved, root)
    })
}

#[test]
fn a_granted_root_removed_before_the_successor_is_refused() -> Result<()> {
    refuses_a_changed_grant(|root| std::fs::remove_dir(root))
}

#[test]
fn a_relaunch_names_the_granted_roots_again() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let output = tempfile::tempdir()?;
        let root = output.path().canonicalize()?;
        let mut args = spawn_arguments();
        args["write_paths_reason"] = json!("Synthetic fixture output");
        args["extra_write_paths"] = json!([root]);
        let original = park(pool, registry, args).await?;
        let (host, io) = next_host(pool, FakeIo::default())?;
        started(host.relaunch(original.run).await);
        let payload = io.payloads.lock().unwrap().last().cloned();
        let payload = payload.expect("a launch payload");
        let root = root.to_str().expect("fixture path").to_owned();
        assert!(payload.sandbox.extra_write_paths.contains(&root));
        assert_eq!(payload.external_write_roots, Some(vec![root]));
        Ok(())
    })
}

fn refuses_a_changed_grant(change: fn(&std::path::Path) -> std::io::Result<()>) -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let output = tempfile::tempdir()?;
        let root = output.path().canonicalize()?.join("granted");
        std::fs::create_dir(&root)?;
        let mut args = spawn_arguments();
        args["write_paths_reason"] = json!("Synthetic fixture output");
        args["extra_write_paths"] = json!([root]);
        let original = park(pool, registry, args).await?;
        let (host, io) = next_host(pool, FakeIo::default())?;
        let outcome =
            relaunch_behind(pool, &host, original.run, async |_| Ok(change(&root)?)).await?;
        match outcome {
            Ok(Relaunch::Refused { run: None, error }) => assert!(
                error.starts_with("resume_external_write_grant_invalid:"),
                "{error}"
            ),
            other => panic!("the changed grant was not refused: {other:?}"),
        }
        assert_eq!(launches(&io), 0);
        assert_restored(pool, &original).await
    })
}

#[test]
fn a_session_that_moves_before_the_successor_is_refused() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let (host, io) = next_host(pool, FakeIo::default())?;
        let outcome = relaunch_behind(pool, &host, original.run, async |tx| {
            tx.execute(
                "UPDATE sessions SET agent_run_id = NULL WHERE id = $1",
                &[&original.child],
            )
            .await?;
            Ok(())
        })
        .await?;
        assert!(
            matches!(outcome, Ok(Relaunch::Refused { .. })),
            "{outcome:?}"
        );
        assert_eq!(launches(&io), 0);
        assert_eq!(successors(pool, original.run).await?, Vec::<Uuid>::new());
        assert_eq!(
            session_row(pool, original.child).await?["agent_run_id"],
            Value::Null
        );
        Ok(())
    })
}

#[test]
fn a_replaced_daemon_does_not_launch_its_successor() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let pause = Arc::new(Pause::default());
        let (host, io) = next_host(
            pool,
            FakeIo {
                prepare_pause: Some(Arc::clone(&pause)),
                ..FakeIo::default()
            },
        )?;
        let mut task = spawn_relaunch(&host, original.run);
        tokio::select! {
            () = pause.entered.notified() => {}
            ended = &mut task => panic!("the relaunch never prepared: {ended:?}"),
        }
        store_epoch(pool, 2).await?;
        let before = stored(pool).await?;
        pause.release.notify_one();
        let outcome = task.await?;
        assert!(
            !matches!(outcome, Ok(Relaunch::Started { .. })),
            "{outcome:?}"
        );
        assert_eq!(launches(&io), 0);
        assert_eq!(stored(pool).await?, before);
        Ok(())
    })
}

#[test]
fn a_stop_before_the_launch_restores_the_original() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let pause = Arc::new(Pause::default());
        let (host, io) = next_host(
            pool,
            FakeIo {
                prepare_pause: Some(Arc::clone(&pause)),
                ..FakeIo::default()
            },
        )?;
        stop_at(&pause, spawn_relaunch(&host, original.run)).await;
        let left = successors(pool, original.run).await?;
        assert_eq!(left.len(), 1);

        let (next, next_io) = next_host(pool, FakeIo::default())?;
        assert_eq!(next.settle_relaunches().await?, 1);
        assert_restored(pool, &original).await?;
        assert_eq!(effects(&next_io), [("revoke", left[0])]);
        assert_eq!(launches(&io), 0);
        Ok(())
    })
}

/// Stop the daemon during the launch, after the request was stored. Returns the successor.
async fn stopped_launch(pool: &Arc<Pool>, original: Uuid) -> Result<Uuid> {
    let pause = Arc::new(Pause::default());
    let (host, _) = next_host(
        pool,
        FakeIo {
            launch_pause: Some(Arc::clone(&pause)),
            ..FakeIo::default()
        },
    )?;
    stop_at(&pause, spawn_relaunch(&host, original)).await;
    let left = successors(pool, original).await?;
    assert_eq!(left.len(), 1);
    assert_eq!(
        run_row(pool, left[0]).await?["resume_metadata_json"]["daemon_stop_resume_phase"],
        "launch_requested"
    );
    Ok(left[0])
}

#[test]
fn a_stop_after_a_live_launch_finishes_the_hand_off_once() -> Result<()> {
    for phase in ["launch_requested", "runtime_persisted", "finalized"] {
        relaunch_fixture(async |pool, registry, _| {
            let original = park(pool, registry, spawn_arguments()).await?;
            let run = stopped_launch(pool, original.run).await?;
            promote_terminal(pool, run).await?;
            if phase == "finalized" {
                // The write of the first hook.
                let relaunch = transitions::Relaunch {
                    original: original.run,
                    successor: run,
                    child_session: original.child,
                };
                transitions::finalize(pool, relaunch).await?;
            } else {
                // The second phase is the stop between the start's writes.
                patch(pool, run, &json!({"daemon_stop_resume_phase": phase})).await?;
            }

            let (next, io) = next_host(pool, FakeIo::default())?;
            assert_eq!(next.settle_relaunches().await?, 1, "{phase}");
            assert_eq!(next.settle_relaunches().await?, 0, "{phase}");
            let row = run_row(pool, run).await?;
            assert_eq!(row["status"], "running", "{phase}");
            assert_eq!(row["terminal_id"], json!(terminal_of(pool, run).await?));
            assert_eq!(
                row["resume_metadata_json"]["daemon_stop_resume_phase"],
                "finalized"
            );
            assert_eq!(waiters(pool, run).await?, json!([PARENT]));
            let messages = recoveries(pool, original.child).await?;
            assert_eq!(messages.as_array().map(Vec::len), Some(1), "{messages}");
            assert_eq!(
                messages[0]["content"],
                format!("Reconnected agent run {run} after daemon restart.")
            );
            assert_eq!(messages[0]["metadata"]["event"], "reconnected");
            assert!(effects(&io).is_empty(), "{phase}");
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn a_stop_after_a_dead_launch_relaunches_once() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let dead = stopped_launch(pool, original.run).await?;
        exit_terminal(pool, dead).await?;

        let (next, io) = next_host(pool, FakeIo::default())?;
        assert_eq!(next.settle_relaunches().await?, 1);
        let runs = successors(pool, dead).await?;
        assert_eq!(runs.len(), 1);
        let row = run_row(pool, dead).await?;
        assert_eq!(row["status"], "cancelled");
        assert_eq!(row["terminal_reason"], "daemon_stop");
        let session = session_row(pool, original.child).await?;
        assert_eq!(session["agent_run_id"], json!(runs[0]));
        assert_eq!(run_row(pool, runs[0]).await?["status"], "running");
        assert_eq!(
            effects(&io),
            [("revoke", dead), ("prepare", runs[0]), ("launch", runs[0])]
        );
        Ok(())
    })
}

#[test]
fn a_launch_in_doubt_is_not_repeated_until_its_terminal_is_dead() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let (host, first) = next_host(
            pool,
            FakeIo {
                lost_hub_replies: 1,
                scan_health: true,
                ..FakeIo::default()
            },
        )?;
        let run = in_doubt(host.relaunch(original.run).await);
        assert_eq!(launches(&first), 1);

        let (next, io) = next_host(
            pool,
            FakeIo {
                scan_health: true,
                ..FakeIo::default()
            },
        )?;
        assert_eq!(next.settle_relaunches().await?, 0);
        assert_eq!(next.retry_parked().await?, 0);
        for candidate in [original.run, run] {
            let outcome = next.relaunch(candidate).await;
            assert!(
                !matches!(outcome, Ok(Relaunch::Started { .. })),
                "{outcome:?}"
            );
        }
        let row = run_row(pool, run).await?;
        assert_eq!(row["status"], "pending");
        assert_eq!(
            row["resume_metadata_json"]["daemon_stop_resume_phase"],
            "launch_requested"
        );
        assert_eq!(launches(&io), 0);
        assert!(
            !effects(&io).contains(&("revoke", run)),
            "a launch in doubt keeps its credential"
        );

        io.effects.lock().unwrap().clear();
        *io.dead_scan_run.lock().unwrap() = Some(run);
        assert_eq!(next.settle_relaunches().await?, 1);
        let runs = successors(pool, run).await?;
        assert_eq!(runs.len(), 1);
        assert_eq!(
            effects(&io),
            [("revoke", run), ("prepare", runs[0]), ("launch", runs[0])]
        );
        Ok(())
    })
}

/// The spawn recovery and the relaunch both know this row. Only the relaunch may act on it.
#[test]
fn an_unconfirmed_prompt_is_stopped_by_the_relaunch_alone() -> Result<()> {
    relaunch_fixture(async |pool, registry, binding| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let run = stopped_launch(pool, original.run).await?;
        let ordinary = read_id(&call(registry, PARENT, spawn_arguments()).await?, "run_id");
        wait_for_status(pool, ordinary, "running").await?;
        for prompted in [run, ordinary] {
            promote_terminal(pool, prompted).await?;
            pool.get()
                .await?
                .execute(
                    "UPDATE agent_runs r SET status = 'running',
                         resume_metadata_json = r.resume_metadata_json
                         || jsonb_build_object('native_spawn_phase', 'prompt',
                             'native_spawn_prompt_terminal_generation', t.attempt_generation)
                     FROM terminals t WHERE r.id = $1 AND t.agent_run_id = r.id",
                    &[&prompted],
                )
                .await?;
            paste_launch_prompt(pool, prompted).await?;
        }

        let (recovery, recovery_io) = next_host(pool, FakeIo::default())?;
        binding.send_replace(Some(recovery));
        let mut control = spawn_arguments();
        control["machine"] = json!(NODE);
        call(registry, PARENT, control).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !effects(&recovery_io).contains(&("stop", ordinary)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the spawn recovery did not run");
        assert!(
            effects(&recovery_io).iter().all(|(_, seen)| *seen != run),
            "the spawn recovery touched a relaunch"
        );

        let (next, io) = next_host(
            pool,
            FakeIo {
                refuse_next_stop: AtomicBool::new(true),
                ..FakeIo::default()
            },
        )?;
        // The process still runs and its stop is not confirmed: nothing is parked.
        assert_eq!(next.settle_relaunches().await?, 0);
        assert!(effects(&io).is_empty());
        assert_eq!(run_row(pool, run).await?["status"], "running");

        assert_eq!(next.settle_relaunches().await?, 1);
        let runs = successors(pool, run).await?;
        assert_eq!(runs.len(), 1);
        assert_eq!(
            effects(&io),
            [
                ("stop", run),
                ("revoke", run),
                ("prepare", runs[0]),
                ("launch", runs[0])
            ]
        );
        assert_eq!(run_row(pool, run).await?["status"], "cancelled");
        Ok(())
    })
}

async fn lease_holder(pool: &Pool) -> Result<Option<Uuid>> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT run_id FROM task_dispatch_mutex WHERE task_id = $1::text::uuid",
            &[&TASK],
        )
        .await?;
    Ok(row.and_then(|row| row.get(0)))
}

#[test]
fn the_claim_stays_with_the_session_and_the_lease_follows_the_live_run() -> Result<()> {
    for (io, live) in [
        (FakeIo::default(), true),
        (
            FakeIo {
                prepare_refuses: true,
                ..FakeIo::default()
            },
            false,
        ),
        (
            FakeIo {
                hub_refuses: true,
                ..FakeIo::default()
            },
            false,
        ),
    ] {
        relaunch_fixture(async |pool, registry, _| {
            let mut args = spawn_arguments();
            args["task_id"] = json!(TASK);
            let original = park(pool, registry, args).await?;
            assert_eq!(lease_holder(pool).await?, None);
            let workspace = session_row(pool, original.child).await?["workspace_path"].clone();
            let (host, _) = next_host(pool, io)?;
            // The dispatcher owns this run's retries.
            assert_eq!(host.retry_parked().await?, 0);
            assert_eq!(successors(pool, original.run).await?, Vec::<Uuid>::new());

            let run = match host.relaunch(original.run).await? {
                Relaunch::Started { run } if live => run,
                Relaunch::Refused { run: Some(run), .. } if !live => run,
                other => panic!("live {live}: {other:?}"),
            };
            assert_eq!(lease_holder(pool).await?, live.then_some(run));
            let client = pool.get().await?;
            let owner: Option<Uuid> = client
                .query_one(
                    "SELECT claimed_by_session_id FROM tasks WHERE id = $1::text::uuid",
                    &[&TASK],
                )
                .await?
                .get(0);
            assert_eq!(owner, Some(original.child));
            drop(client);
            let session = session_row(pool, original.child).await?;
            assert_eq!(session["workspace_path"], workspace);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn the_retry_counts_a_refusal_and_stops_at_the_bound() -> Result<()> {
    let expected = recorded("relaunch-parked-retry-stops-at-the-failure-bound")?;
    relaunch_fixture(async |pool, registry, _| {
        let spent = park(pool, registry, spawn_arguments()).await?;
        let other = park(pool, registry, spawn_arguments()).await?;
        for (parked, input) in [&spent, &other].into_iter().zip(
            expected["input"]["parked"]
                .as_array()
                .expect("recorded runs"),
        ) {
            for _ in 0..input["metadata"][FAILURE_COUNT].as_u64().expect("count") {
                transitions::count_failure(pool, parked.run).await?;
            }
        }
        patch(pool, other.run, &json!({"provider": "synthetic-provider"})).await?;
        let (host, io) = next_host(pool, FakeIo::default())?;
        assert_eq!(
            json!(host.retry_parked().await?),
            expected["expect"]["result"]
        );
        for (parked, recorded) in [&spent, &other].into_iter().zip(
            expected["expect"]["rows"]["agent_runs"]
                .as_array()
                .expect("recorded rows"),
        ) {
            assert_eq!(
                run_row(pool, parked.run).await?["resume_metadata_json"][FAILURE_COUNT],
                recorded["resume_metadata_json"][FAILURE_COUNT]
            );
            assert_restored(pool, parked).await?;
        }
        assert!(effects(&io).is_empty());
        Ok(())
    })
}

/// Python starts each successor at zero, so a launch that always fails never reaches the bound.
#[test]
fn a_successor_that_never_ran_keeps_the_failure_count() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let mut parked = park(pool, registry, spawn_arguments()).await?.run;
        let (host, io) = next_host(
            pool,
            FakeIo {
                hub_refuses: true,
                ..FakeIo::default()
            },
        )?;
        for count in 1..=3 {
            assert_eq!(host.retry_parked().await?, 0);
            let next = successors(pool, parked).await?;
            assert_eq!(next.len(), 1, "attempt {count}");
            parked = next[0];
            let row = run_row(pool, parked).await?;
            assert_eq!(row["status"], "cancelled");
            assert_eq!(row["resume_metadata_json"][FAILURE_COUNT], count);
        }
        assert_eq!(host.retry_parked().await?, 0);
        assert_eq!(launches(&io), 3);
        assert_eq!(successors(pool, parked).await?, Vec::<Uuid>::new());
        Ok(())
    })
}

#[test]
fn a_successor_that_never_ran_keeps_the_retry_window() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        // One second is left of the 24 hours.
        pool.get()
            .await?
            .execute(
                "UPDATE agent_runs SET completed_at = now() - interval '23:59:59' WHERE id = $1",
                &[&original.run],
            )
            .await?;
        let (host, io) = next_host(
            pool,
            FakeIo {
                hub_refuses: true,
                ..FakeIo::default()
            },
        )?;
        let outcome = host.relaunch(original.run).await?;
        assert!(
            matches!(outcome, Relaunch::Refused { run: Some(_), .. }),
            "{outcome:?}"
        );
        assert_eq!(launches(&io), 1);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(host.retry_parked().await?, 0);
        assert_eq!(launches(&io), 1, "the window started again");
        Ok(())
    })
}

#[test]
fn the_retry_relaunches_a_parked_run_without_a_task() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let original = park(pool, registry, spawn_arguments()).await?;
        let (host, io) = next_host(pool, FakeIo::default())?;
        assert_eq!(host.retry_parked().await?, 1);
        assert_eq!(host.retry_parked().await?, 0);
        let runs = successors(pool, original.run).await?;
        assert_eq!(runs.len(), 1);
        assert_eq!(run_row(pool, runs[0]).await?["status"], "running");
        assert_eq!(launches(&io), 1);
        Ok(())
    })
}

/// A relaunch starts in the checkout of its own run and keeps it from expiry. The checkout and
/// the run of another agent stay as they were.
#[cfg(unix)]
#[test]
fn a_relaunch_touches_only_the_checkout_of_its_run() -> Result<()> {
    const CLONE: &str = "SELECT to_jsonb(c) FROM clones c WHERE id = $1";
    relaunch_fixture(async |pool, registry, _| {
        let own = ExpiryFixture::new(pool, "active").await?;
        let family = own.family(pool, None);
        let other = tempfile::tempdir()?;
        let other_path = other.path().canonicalize()?;
        git(&other_path, &["init", "--quiet", "--initial-branch=main"])?;
        let clone = Uuid::new_v4();
        pool.get()
            .await?
            .execute(
                "INSERT INTO clones (id, project_id, machine_id, clone_path, branch_name, status)
                 VALUES ($1, $2::text::uuid, $3::text::uuid, $4, 'main', 'active')",
                &[&clone, &PROJECT, &MACHINE, &other_path.to_str()],
            )
            .await?;
        let mut args = spawn_arguments();
        args["clone_id"] = json!(clone);
        let bystander = read_id(&call(registry, PARENT, args).await?, "run_id");
        wait_for_status(pool, bystander, "running").await?;
        let mut args = spawn_arguments();
        args["worktree_id"] = json!(own.id);
        let original = park(pool, registry, args).await?;
        let before = (
            json_of(pool, CLONE, clone).await?,
            run_row(pool, bystander).await?,
        );

        let launch = Arc::new(Pause::default());
        let (host, io) = next_host(
            pool,
            FakeIo {
                launch_pause: Some(Arc::clone(&launch)),
                ..FakeIo::default()
            },
        )?;
        let task = spawn_relaunch(&host, original.run);
        tokio::time::timeout(Duration::from_secs(5), launch.entered.notified()).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE worktrees SET status = 'merged', cleanup_after = '2020-01-01T00:00:00Z'
                 WHERE id = $1",
                &[&own.id],
            )
            .await?;
        assert_eq!(
            run_isolation(&family, Isolation::ExpiredWorktrees, || false).await?,
            0,
            "expiry took the checkout of a launching successor"
        );
        launch.release.notify_one();
        let run = started(task.await?);

        let new = run_row(pool, run).await?;
        assert_eq!(new["worktree_id"], json!(own.id));
        assert_eq!(new["clone_id"], Value::Null);
        assert_eq!(
            session_row(pool, original.child).await?["workspace_path"],
            json!(own.path)
        );
        assert_eq!(
            run_isolation(&family, Isolation::ExpiredWorktrees, || false).await?,
            0,
            "expiry took the checkout of a live successor"
        );
        assert!(own.path.is_dir());
        assert_eq!(io.cleanup_count.load(Ordering::SeqCst), 0);
        assert!(other_path.is_dir());
        assert_eq!(
            (
                json_of(pool, CLONE, clone).await?,
                run_row(pool, bystander).await?,
            ),
            before,
            "the other agent's checkout or run changed"
        );
        Ok(())
    })
}

/// The first hook of a successor finalizes its hand-off while the launch reply is still open. It
/// settles its own relaunch only, and the launch that comes back finds it settled.
#[test]
fn a_first_hook_during_the_launch_settles_only_its_own_relaunch() -> Result<()> {
    relaunch_fixture(async |pool, registry, _| {
        let first = park(pool, registry, spawn_arguments()).await?;
        let second = park(pool, registry, spawn_arguments()).await?;
        let (host, _) = next_host(
            pool,
            FakeIo {
                lost_hub_replies: 1,
                ..FakeIo::default()
            },
        )?;
        let waiting = in_doubt(host.relaunch(second.run).await);
        let second_state = async || -> Result<Value> {
            Ok(json!([
                run_row(pool, second.run).await?,
                run_row(pool, waiting).await?,
                session_row(pool, second.child).await?,
                waiters(pool, second.run).await?,
                waiters(pool, waiting).await?,
                recoveries(pool, second.child).await?,
            ]))
        };
        let before = second_state().await?;

        let launch = Arc::new(Pause::default());
        let (host, io) = next_host(
            pool,
            FakeIo {
                launch_pause: Some(Arc::clone(&launch)),
                ..FakeIo::default()
            },
        )?;
        let task = spawn_relaunch(&host, first.run);
        tokio::time::timeout(Duration::from_secs(5), launch.entered.notified()).await?;
        let [run] = successors(pool, first.run).await?[..] else {
            anyhow::bail!("the relaunch has no single successor");
        };
        // The write of the first hook.
        transitions::finalize(
            pool,
            transitions::Relaunch {
                original: first.run,
                successor: run,
                child_session: first.child,
            },
        )
        .await?;
        launch.release.notify_one();

        assert_eq!(started(task.await?), run);
        assert_eq!(launches(&io), 1);
        let new = run_row(pool, run).await?;
        assert_eq!(new["status"], "running");
        assert_eq!(new["pid"], 12345);
        assert_eq!(
            new["resume_metadata_json"]["daemon_stop_resume_phase"],
            "finalized"
        );
        assert_eq!(waiters(pool, run).await?, json!([PARENT]));
        assert_eq!(
            recoveries(pool, first.child)
                .await?
                .as_array()
                .map(Vec::len),
            Some(1),
            "the parent is told once"
        );
        assert_eq!(second_state().await?, before, "the other relaunch changed");
        Ok(())
    })
}

/// The successor is written only while its project and definition still allow it. The change
/// lands after the relaunch checked both and before it writes.
#[test]
fn authority_that_ends_before_the_successor_is_refused() -> Result<()> {
    for (change, expected) in [
        (
            "DELETE FROM agent_definitions WHERE name = 'synthetic-open-recipient'",
            "resume_agent_definition_unavailable:synthetic-open-recipient",
        ),
        (
            "UPDATE agent_definitions SET enabled = false WHERE name = 'synthetic-open-recipient'",
            "resume_agent_definition_unavailable:synthetic-open-recipient",
        ),
        (
            "WITH elsewhere AS (INSERT INTO projects (id, name)
                 VALUES ('91000000-0000-4000-8000-0000000000ff', 'elsewhere') RETURNING id)
             UPDATE sessions SET project_id = elsewhere.id FROM elsewhere
             WHERE sessions.agent_run_id IN (SELECT id FROM agent_runs
                 WHERE terminal_reason = 'daemon_stop')",
            "resume_preflight_failed:",
        ),
    ] {
        relaunch_fixture(async |pool, registry, _| {
            let original = park(pool, registry, spawn_arguments()).await?;
            let (host, io) = next_host(pool, FakeIo::default())?;
            let outcome = relaunch_behind(pool, &host, original.run, async |tx| {
                let changed = tx.execute(change, &[]).await?;
                anyhow::ensure!(changed == 1, "{change} changed {changed} rows");
                Ok(())
            })
            .await?;
            match outcome {
                Ok(Relaunch::Refused { run: None, error }) => {
                    assert!(error.starts_with(expected), "{change}: {error}");
                }
                other => panic!("{change}: not refused: {other:?}"),
            }
            assert_eq!(launches(&io), 0, "{change}");
            assert_eq!(
                successors(pool, original.run).await?,
                Vec::<Uuid>::new(),
                "{change}"
            );
            Ok(())
        })?;
    }
    Ok(())
}

/// A definition change that is not committed yet cannot land between the relaunch's check and
/// its successor: nothing is written, and the committed change then refuses the run.
#[test]
fn a_definition_change_in_progress_holds_back_the_successor() -> Result<()> {
    for change in [
        "DELETE FROM agent_definitions WHERE name = 'synthetic-open-recipient'".to_owned(),
        "UPDATE agent_definitions SET enabled = false WHERE name = 'synthetic-open-recipient'"
            .to_owned(),
        // A disabled row of the project goes ahead of the enabled global one.
        format!(
            "INSERT INTO agent_definitions
             SELECT (jsonb_populate_record(d, jsonb_build_object(
                 'id', gen_random_uuid(), 'project_id', '{PROJECT}', 'enabled', false))).*
             FROM agent_definitions d WHERE d.name = 'synthetic-open-recipient'"
        ),
    ] {
        relaunch_fixture(async |pool, registry, _| {
            let original = park(pool, registry, spawn_arguments()).await?;
            let (host, io) = next_host(pool, FakeIo::default())?;
            let outcome = pool
                .transaction(None, async |tx| {
                    let changed = tx.execute(&change, &[]).await?;
                    anyhow::ensure!(changed == 1, "{change} changed {changed} rows");
                    Ok(spawn_relaunch(&host, original.run).await?)
                })
                .await?;
            assert!(
                matches!(outcome, Err(gobby_daemon::agent_spawn::SpawnError::Failed)),
                "{change}: {outcome:?}"
            );
            assert_eq!(launches(&io), 0, "{change}");
            assert_restored(pool, &original).await?;

            match spawn_relaunch(&host, original.run).await? {
                Ok(Relaunch::Refused { error, .. }) => assert_eq!(
                    error, "resume_agent_definition_unavailable:synthetic-open-recipient",
                    "{change}"
                ),
                other => panic!("{change}: not refused: {other:?}"),
            }
            assert_eq!(launches(&io), 0, "{change}");
            Ok(())
        })?;
    }
    Ok(())
}
