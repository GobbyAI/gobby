//! A run's first hook that waited in the inbox while the daemon was down (#27277).
//!
//! The replay carries no verified token (gingress execute/replay.rs), so it may neither fill in
//! the run's stored row nor create another one for the run's conversation.

use super::*;
use crate::hook_handlers::test_support::with_hook_database_on;

const PROJECT: &str = "27277000-0000-4000-8000-0000000000b1";
const OWNER: &str = "27277000-0000-4000-8000-0000000000b2";
const RUN: &str = "27277000-0000-4000-8000-0000000000a1";
/// The run's stored session, whose conversation is still its own id.
const OWN: &str = "27277000-0000-4000-8000-000000000001";
/// A launch id of no stored session.
const UNKNOWN: &str = "27277000-0000-4000-8000-0000000000ff";
/// The conversation the run's CLI chose.
const CONVERSATION: &str = "conversation-new";
const HORIZON: i64 = 1_800_000_000_000;

/// The hooks of the CLIs that choose their own conversation, the start first.
const HOOKS: [(&str, &[(&str, &str)]); 4] = [
    (
        "codex",
        &[
            ("SessionStart", "SessionStart"),
            ("PreCompact", "PreCompact"),
            ("PreToolUse", "PreToolUse"),
        ],
    ),
    (
        "grok",
        &[
            ("session_start", "SessionStart"),
            ("pre_compact", "PreCompact"),
            ("pre_tool_use", "PreToolUse"),
        ],
    ),
    (
        "droid",
        &[
            ("SessionStart", "SessionStart"),
            ("PreCompact", "PreCompact"),
            ("PreToolUse", "PreToolUse"),
        ],
    ),
    (
        "agy",
        &[
            ("SessionStart", "SessionStart"),
            ("PreToolUse", "PreToolUse"),
        ],
    ),
];

/// Control, passes on RED: queued as ghook queues it for a spawned seat, a first hook names the
/// launch id and the run (ghook dispatch.rs:537-556). The replay is held to the stored row, whose
/// conversation is another (front_door/hook_execution/replay.rs `event_row`), so it is refused.
#[test]
fn a_replayed_first_hook_of_a_run_changes_no_conversation() -> Result<()> {
    each_hook(|named| {
        let after = replayed(named, OWN, Some(OWN))?;
        Ok(after.sessions == [(OWN.to_owned(), OWN.to_owned())])
    })
}

/// Control for the row above, passes on RED: the same replay runs once the stored row holds its
/// conversation. A queued tool decision is dropped and never runs.
#[test]
#[allow(clippy::print_stderr)]
fn a_replayed_hook_of_a_run_uses_the_row_of_its_conversation() -> Result<()> {
    each_hook(|named| {
        let after = replayed(named, CONVERSATION, Some(OWN))?;
        let holds = after.ran == (named.2 != "PreToolUse")
            && after.sessions == [(OWN.to_owned(), CONVERSATION.to_owned())];
        if !holds {
            eprintln!(
                "{} {}: ran {}, queued {}, sessions {:?}, drain took {:?}",
                named.0, named.2, after.ran, after.queued, after.sessions, after.took
            );
        }
        Ok(holds)
    })
}

/// Queued with the run id and no launch id, a first hook creates no row for the run's
/// conversation. RED for PreCompact: the replay creates one.
#[test]
fn a_replayed_first_hook_that_names_only_its_run_creates_no_row() -> Result<()> {
    each_hook(|named| {
        let after = replayed(named, OWN, None)?;
        Ok(after.sessions == [(OWN.to_owned(), OWN.to_owned())])
    })
}

/// The same with a launch id that no stored session has. RED for PreCompact: the replay creates a
/// row.
#[test]
fn a_replayed_first_hook_that_names_an_unknown_session_creates_no_row() -> Result<()> {
    each_hook(|named| {
        let after = replayed(named, OWN, Some(UNKNOWN))?;
        Ok(after.sessions == [(OWN.to_owned(), OWN.to_owned())])
    })
}

/// A queued hook held to a run waits only while it can still run: it stays while the run and its
/// child go on, and is archived once either has ended. It changes no session.
#[test]
fn a_replay_held_to_a_run_is_archived_once_the_run_or_its_child_ends() -> Result<()> {
    let kept = replayed(("codex", "PreCompact", "PreCompact"), OWN, None)?;
    assert!(kept.queued, "the run goes on");
    let ends = [
        format!("UPDATE agent_runs SET status = 'success' WHERE id = '{RUN}'"),
        format!("UPDATE sessions SET status = 'expired' WHERE id = '{OWN}'"),
    ];
    for end in &ends {
        each_hook(|named| {
            let after = replayed_after(named, OWN, None, end)?;
            Ok(!after.queued && !after.ran && after.sessions == [(OWN.to_owned(), OWN.to_owned())])
        })?;
    }
    Ok(())
}

/// Fails with every hook for which `holds` is false.
fn each_hook(holds: impl Fn((&str, &str, &str)) -> Result<bool>) -> Result<()> {
    let mut wrong = Vec::new();
    for (cli, hooks) in HOOKS {
        for (hook, event) in hooks {
            if !holds((cli, hook, event))? {
                wrong.push(format!("{cli} {event}"));
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
    Ok(())
}

/// The state after the drain took one queued hook.
struct After {
    /// The replay ran the hook and settled it.
    ran: bool,
    /// The hook is still in the inbox.
    queued: bool,
    /// Every stored session with its conversation.
    sessions: Vec<(String, String)>,
    /// How long the drain took.
    took: std::time::Duration,
}

/// Queues the hook `named` of [`CONVERSATION`] and runs the recovery drain, with `stored` as the
/// conversation of the run's row.
fn replayed(named: (&str, &str, &str), stored: &str, launch_id: Option<&str>) -> Result<After> {
    replayed_after(named, stored, launch_id, "")
}

/// [`replayed`], once `change` has been made to the stored rows.
fn replayed_after(
    named: (&str, &str, &str),
    stored: &str,
    launch_id: Option<&str>,
    change: &str,
) -> Result<After> {
    const ENVELOPE: &str = "n-1799999999999-run-first-hook";
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    with_hook_database_on(&mut runtime, async |pool| {
        let home = tempfile::tempdir()?;
        let checkout = home.path().join("checkout");
        fs::create_dir_all(checkout.join(".gobby"))?;
        fs::write(
            checkout.join(".gobby/project.json"),
            json!({"id": PROJECT, "name": "run-first-hook"}).to_string(),
        )?;
        seed(&pool, named.0, stored).await?;
        pool.get().await?.batch_execute(change).await?;
        let fixture = PeriodicInboxFixture::new_for_replays(home.path(), Arc::clone(&pool)).await?;
        let envelope = envelope(fixture.hub, &checkout, named, CONVERSATION, launch_id);
        fs::write(
            fixture.inbox.join(format!("{ENVELOPE}.json")),
            serde_json::to_vec(&envelope)?,
        )?;
        let started = std::time::Instant::now();
        fixture
            .recovery()?
            .step
            .run(
                &fixture.family,
                StepInput {
                    spawn: SpawnKind::Respawn,
                    restart_horizon_ms: HORIZON,
                    drain: None,
                    outcome: None,
                    barrier: None,
                    barrier_complete: None,
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("inbox recovery failed: {error:?}"))?;
        let took = started.elapsed();
        let after = After {
            took,
            ran: Ledger::new(fixture.inbox.clone())
                .is_processed(ENVELOPE)
                .await?,
            queued: fixture.inbox.join(format!("{ENVELOPE}.json")).exists(),
            sessions: sessions(&pool).await?,
        };
        fixture.shutdown().await;
        Ok(after)
    })
}

/// The hub machine, the project, and a running run of `cli` whose session holds `stored`.
async fn seed(pool: &Pool, cli: &str, stored: &str) -> Result<()> {
    let hub = Uuid::from_u128(1);
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ('{OWNER}', 'run-first-hook@example.test', 'Fixture', 'unused');
             INSERT INTO machines (id, hostname, owner_user_id) VALUES ('{hub}', 'test', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'run-first-hook');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                    seq_num, session_type)
             VALUES ('{OWN}', '{stored}', '{hub}', '{cli}', '{PROJECT}', 'active', 1, 'terminal');
             INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                    status, prompt)
             VALUES ('{RUN}', '{hub}', '{OWN}', '{OWN}', '{cli}', 'running', 'fixture');
             UPDATE sessions SET agent_run_id = '{RUN}', agent_depth = 1 WHERE id = '{OWN}'"
        ))
        .await?;
    Ok(())
}

fn envelope(
    hub: Uuid,
    checkout: &Path,
    (cli, hook, event): (&str, &str, &str),
    conversation: &str,
    launch_id: Option<&str>,
) -> Value {
    let mut input = json!({
        "session_id": conversation,
        "cwd": checkout,
        "machine_id": hub,
        "hook_event_name": event,
        "terminal_context": {"marker": "queued"},
    });
    match event {
        "SessionStart" => input["source"] = json!("startup"),
        "PreCompact" => input["trigger"] = json!("manual"),
        _ => {
            input["tool_name"] = json!("Read");
            input["tool_input"] = json!({"file_path": "README.md"});
            input["tool_use_id"] = json!("synthetic-tool");
        }
    }
    let mut headers = json!({
        "X-Gobby-Project-Id": PROJECT,
        "X-Gobby-Session-Id": conversation,
        "X-Gobby-Agent-Run-Id": RUN,
    });
    if let Some(launch_id) = launch_id {
        headers["X-Gobby-Session-Id"] = json!(launch_id);
        input["terminal_context"]["gobby_session_id"] = json!(launch_id);
    }
    json!({
        "schema_version": 1,
        "enqueued_at": "2026-12-25T00:00:00Z",
        "critical": false,
        "response_capability": "hook-response.v1",
        "hook_type": hook,
        "source": cli,
        "input_data": input,
        "headers": headers,
    })
}

/// Every stored session with its conversation.
async fn sessions(pool: &Pool) -> Result<Vec<(String, String)>> {
    let rows = pool
        .transaction::<_, TransactionError, _>(None, async |tx| {
            tx.query(
                "SELECT id::text, external_id FROM sessions ORDER BY external_id",
                &[],
            )
            .await
        })
        .await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}
