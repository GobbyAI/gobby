//! Rows for the agent lane, each through the hook door on a migrated run database.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow, ensure};
use gobby_core::admission::{PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::process_identity::table::process_facts;
use gobby_core::route_family::BoxFut;
use gobby_daemon::hook_cli_claim_store::HookCliClaimStore;
use gobby_daemon::hook_preparation_reads::read_preparation_selection;
use gobby_daemon::hook_process_liveness::SystemLiveness;
use gobby_ingress::sessions::cli_claim::{ClaimDecision, Claimant, StartupPin, decide_cli_claim};
use gobby_ingress::sessions::coordinator::StartupKey;
use gobby_ingress::sessions::preparation::{SelectedSession, Selection};
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, PassProject, RuleDriver,
};
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::{
    Delivery, EXTERNAL, HUB, Hub, PROJECT, Parts, Recorder, SESSION, allow, binding,
    claude_render_for, run,
};

const OTHER: &str = "22222222-3333-4444-8555-666666666666";
const TERMINAL: &str = "55555555-6666-4777-8888-999999999999";
/// A hook process no test process holds.
const HOOK_PID: u32 = 918_273_645;
const CHILD_EXTERNAL: &str = "grok-child-1";
const MODEL: &str = "claude-opus-5-5";

/// The session's whole row, every column.
fn row(hub: &Hub, id: &str) -> Result<Value> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let row = admin.query_one(
        "SELECT to_jsonb(s)::text FROM sessions s WHERE id = $1::text::uuid",
        &[&id],
    )?;
    Ok(serde_json::from_str(row.get(0))?)
}

/// The session's stored variables.
fn stored(hub: &Hub, id: &str) -> Result<Value> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let row = admin.query_one(
        "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
        &[&id],
    )?;
    Ok(serde_json::from_str(row.get(0))?)
}

/// The subagent counter and its flag.
fn subagents(hub: &Hub, id: &str) -> Result<(Value, Value)> {
    let variables = stored(hub, id)?;
    Ok((
        variables["subagent_count"].clone(),
        variables["is_subagent"].clone(),
    ))
}

/// Stores one wait that `SESSION` holds on `owner`.
fn waiting(hub: &Hub, id: &str, owner: &str) -> Result<()> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO coordination_waits
             (id, waiter_session_id, owner_session_id, condition_key, coordination_key,
              expires_at, outcome)
         VALUES ($1, $2::text::uuid, $3::text::uuid, $1, $1, now() + interval '1 hour', 'waiting')",
        &[&id, &SESSION, &owner],
    )?;
    Ok(())
}

/// Each wait's id and outcome, and whether it is completed and delivered.
fn waits(hub: &Hub) -> Result<Vec<(String, String, bool, bool)>> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let rows = admin.query(
        "SELECT id, outcome, completed_at IS NOT NULL, delivered_at IS NOT NULL
         FROM coordination_waits ORDER BY id",
        &[],
    )?;
    Ok(rows
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect())
}

fn wait(id: &str, outcome: &str, ended: bool) -> (String, String, bool, bool) {
    (id.to_owned(), outcome.to_owned(), ended, ended)
}

/// A Claude prompt that reports its effort and model.
fn prompt(hub: &Hub) -> Delivery {
    Delivery::claude(
        "user-prompt-submit",
        EpochScope::Local,
        json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "UserPromptSubmit",
            "prompt": "hello",
            "reasoning_effort": "high",
            "model": MODEL,
        }),
    )
    .header(SESSION)
}

/// Runs `delivery` and requires an answer.
fn answered(hub: &Hub, delivery: &Delivery) -> Result<Map<String, Value>> {
    let pass = Recorder::new(allow);
    let outcome = run(&binding(hub, Parts::with(&pass)), delivery)?;
    Ok(outcome.map_err(|error| anyhow!("{error:?}"))?.response)
}

/// A hub with the Claude session, a second session, two active subagents, two background
/// waits and one wait on the second session.
fn busy_parent() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(OTHER, "claude-external-2", HUB, "claude", PROJECT)?;
    hub.variables(SESSION, &json!({"subagent_count": 2, "is_subagent": true}))?;
    waiting(&hub, "foreign", OTHER)?;
    waiting(&hub, "self_a", SESSION)?;
    waiting(&hub, "self_b", SESSION)?;
    Ok(hub)
}

/// `_agent.py`: a parent prompt starts with no subagents and no background waits.
#[test]
fn a_parent_prompt_resets_subagents_and_ends_its_background_waits() -> Result<()> {
    let hub = busy_parent()?;
    answered(&hub, &prompt(&hub))?;
    assert_eq!(subagents(&hub, SESSION)?, (json!(0), json!(false)));
    assert_eq!(
        waits(&hub)?,
        vec![
            wait("foreign", "waiting", false),
            wait("self_a", "cancelled", true),
            wait("self_b", "cancelled", true),
        ]
    );
    Ok(())
}

#[test]
fn a_parent_prompt_records_its_effort_and_model() -> Result<()> {
    let hub = busy_parent()?;
    answered(&hub, &prompt(&hub))?;
    let row = row(&hub, SESSION)?;
    assert_eq!(
        (&row["reasoning_effort"], &row["model"]),
        (&json!("high"), &json!(MODEL))
    );
    Ok(())
}

/// `_agent.py:249`: a prompt that matches an installed skill's triggers gets its suggestion;
/// any other prompt gets none.
#[test]
fn a_prompt_that_matches_a_skills_triggers_gets_its_suggestion() -> Result<()> {
    const SKILL: &str = "synthetic-lantern";
    let hub = busy_parent()?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO skills (id, project_id, name, description, content, source, enabled, metadata)
         VALUES ('4e000000-0000-4000-8000-0000000003b1', $1::text::uuid, $2, 'Synthetic skill.',
                 'Synthetic.', 'project', true, $3)",
        &[
            &PROJECT,
            &SKILL,
            &json!({"gobby": {"triggers": ["polish lantern"]}}),
        ],
    )?;
    for (text, suggested) in [("please polish the lantern", true), ("hello", false)] {
        let mut delivery = prompt(&hub);
        delivery.input["prompt"] = json!(text);
        let response = answered(&hub, &delivery)?;
        let context = response
            .get("hookSpecificOutput")
            .and_then(|output| output["additionalContext"].as_str())
            .unwrap_or_default();
        assert_eq!(context.contains(SKILL), suggested, "{text}: {context}");
    }
    Ok(())
}

/// A subagent's start counts it on its parent and its stop takes it off; a further stop leaves
/// the count at zero.
#[test]
fn subagent_starts_and_stops_move_the_parents_count() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.variables(SESSION, &json!({}))?;
    for (hook_type, name, expected) in [
        ("subagent-start", "SubagentStart", (json!(1), json!(true))),
        ("subagent-stop", "SubagentStop", (json!(0), json!(false))),
        ("subagent-stop", "SubagentStop", (json!(0), json!(false))),
    ] {
        let delivery = Delivery::claude(
            hook_type,
            EpochScope::Local,
            json!({
                "session_id": EXTERNAL,
                "cwd": hub.project_dir,
                "machine_id": HUB,
                "hook_event_name": name,
                "agent_id": "agent-1",
                "agent_type": "synthetic",
            }),
        )
        .header(SESSION);
        answered(&hub, &delivery)?;
        assert_eq!(subagents(&hub, SESSION)?, expected, "{name}");
    }
    Ok(())
}

/// A CLI process: its pid and its start in seconds since the epoch, as the process table
/// reports it.
#[derive(Clone, Copy)]
struct Cli {
    pid: u32,
    born: f64,
}

impl Cli {
    /// The live process `pid`, read once. The door re-reads a local CLI's start from the live
    /// process (`enrich_admitted_context`), so every CLI a hook names must be live and every
    /// stored start must be the one the process table reports.
    fn live(pid: u32) -> Result<Self> {
        let facts = process_facts(pid).ok_or_else(|| anyhow!("process {pid} is unreadable"))?;
        Ok(Self {
            pid,
            born: facts.birth.created_at,
        })
    }

    /// This test's own process.
    fn this_process() -> Result<Self> {
        Self::live(std::process::id())
    }

    /// The start as the socket peer reports it, in whole microseconds.
    fn start(self) -> ProcessStart {
        ProcessStart::from_unix_micros((self.born * 1_000_000.0).round() as i64)
    }
}

/// A second live CLI: a child process this test spawns and kills when dropped.
struct OtherCli {
    process: std::process::Child,
    cli: Cli,
}

impl OtherCli {
    fn spawn() -> Result<Self> {
        let process = std::process::Command::new("sleep").arg("60").spawn()?;
        let mut other = Self {
            cli: Cli { pid: 0, born: 0.0 },
            process,
        };
        other.cli = Cli::live(other.process.id())?;
        Ok(other)
    }
}

impl Drop for OtherCli {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// The terminal context a hook reports for `cli`.
fn process(cli: Cli) -> Value {
    json!({
        "gobby_terminal_id": TERMINAL,
        "parent_pid": cli.pid,
        "parent_create_time": cli.born,
    })
}

/// Pins the child's thread to `cli`, as the child's own start does. Without a pin the door
/// refuses the child's prompt as unpinned (session_claimant.py:388-399).
fn pin_child(hub: &Hub, cli: Cli) -> Result<()> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO session_startup_marks (machine_id, source, external_id, cli_pid, cli_create_time)
         VALUES ($1::text::uuid, 'grok', $2, $3, $4)",
        &[
            &HUB,
            &CHILD_EXTERNAL,
            &i32::try_from(cli.pid)?,
            &cli.born,
        ],
    )?;
    Ok(())
}

/// A Grok parent run by `parent` in a live native terminal, with one background wait.
fn grok_parent(parent: Cli) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, "grok-parent-1", HUB, "grok", PROJECT)?;
    hub.variables(SESSION, &json!({}))?;
    waiting(&hub, "self_a", SESSION)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET terminal_context = $2::text::jsonb WHERE id = $1::text::uuid",
        &[&SESSION, &process(parent).to_string()],
    )?;
    admin.execute(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id,
                                session_id, locator, locator_key, host_epoch)
         VALUES ($1::text::uuid, 'native', 'gobby', 'live', 'fixture-child', $2::text::uuid,
                 $3::text::uuid, $4::text::uuid, '{}', 'fixture-child', 'fixture-epoch')",
        &[&TERMINAL, &HUB, &PROJECT, &SESSION],
    )?;
    Ok(hub)
}

/// A prompt from a Grok child whose hook process runs under `cli`. The door keeps the
/// reported `parent_pid` only for the CLI the claim proves.
fn child_prompt(hub: &Hub, cli: Cli) -> Delivery {
    let start = cli.start();
    let claimant = PeerClaimant::Cli {
        parent_pid: cli.pid,
        cli_pid: cli.pid,
        start,
    };
    Delivery::claude(
        "user_prompt_submit",
        EpochScope::Local,
        json!({
            "sessionId": CHILD_EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hookEventName": "user_prompt_submit",
            "prompt": "hello",
            "reasoning_effort": "high",
            "model": "grok-child-model",
            "terminal_context": process(cli),
        }),
    )
    .source("grok")
    .peer(Some(VerifiedSocketPeer::new(
        HOOK_PID,
        start,
        Some(claimant),
    )))
}

/// Reads, before the child's prompt, the two links the door follows for it: step (a) the claim
/// proves the child's CLI `child`, and step (c) the native-child lookup over the context the
/// child reports finds the parent's row exactly when `finds_parent`. A control passes (a) and
/// misses (c), so only the process match decides it.
fn child_links(hub: &Hub, child: Cli, finds_parent: bool) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let store = HookCliClaimStore::new(&hub.pool);
        let pin = StartupPin {
            cli_pid: child.pid,
            cli_create_time: child.start().legacy_seconds(),
        };
        let key = StartupKey {
            machine_id: HUB,
            source: SessionSource::Grok,
            external_id: CHILD_EXTERNAL,
        };
        let claim = decide_cli_claim(
            &store,
            &SystemLiveness,
            None,
            Some(Claimant::Cli(pin)),
            key,
            false,
        )
        .await;
        ensure!(
            matches!(claim, Ok(ClaimDecision::Proven(_))),
            "step a: the child's claim is not proven: {claim:?}"
        );
        let sink: StatusSink = Arc::new(|_| panic!("step c: the lookup wrote a status"));
        let machine = Uuid::parse_str(HUB)?;
        let rows = HookRows::new(&hub.pool, &sink, None, machine);
        let mut data = Map::new();
        data.insert("terminal_context".to_owned(), process(child));
        let event = HookEvent {
            event_type: HookEventType::BeforeAgent,
            session_id: CHILD_EXTERNAL.into(),
            source: SessionSource::Grok,
            timestamp: time::OffsetDateTime::UNIX_EPOCH,
            data,
            machine_id: None,
            cwd: None,
            user_id: None,
            project_id: None,
            task_id: None,
            workflow_id: None,
            metadata: Default::default(),
            lifecycle: Default::default(),
        };
        let project = PassProject::Project(Uuid::parse_str(PROJECT)?);
        let selected =
            read_preparation_selection(&rows, machine, project, &event, Selection::NativeGrokChild)
                .await;
        let found = match &selected {
            Ok(SelectedSession::Candidate(found)) if found.row.id == SESSION => true,
            Ok(SelectedSession::Miss) => false,
            _ => {
                return Err(anyhow!(
                    "step c: the native-child lookup failed: {selected:?}"
                ));
            }
        };
        ensure!(
            found == finds_parent,
            "step c: the native-child lookup found the parent: {found}, expected {finds_parent}"
        );
        Ok(())
    })
}

/// The number of session rows that carry the child's own thread id.
fn child_rows(hub: &Hub) -> Result<i64> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let found = admin.query_one(
        "SELECT count(*) FROM sessions WHERE external_id = $1",
        &[&CHILD_EXTERNAL],
    )?;
    Ok(found.get(0))
}

/// T2. A Grok child shares its parent's terminal, so its prompts bind the parent's row. The
/// first counts the child (`_agent.py:110`); a later one finds it active. None resets the
/// count, ends the parent's waits or records the child's effort and model
/// (`_model_observation.py:53`). Steps (a) to (c) name the first broken link before the count.
#[test]
fn a_native_child_prompt_counts_once_and_leaves_the_rest_of_its_parent() -> Result<()> {
    let parent = Cli::this_process()?;
    let hub = grok_parent(parent)?;
    pin_child(&hub, parent)?;
    child_links(&hub, parent, true)?;
    for _ in 0..2 {
        answered(&hub, &child_prompt(&hub, parent))?;
        assert_eq!(
            child_rows(&hub)?,
            0,
            "step b: the child was registered as its own session"
        );
        assert_eq!(
            row(&hub, SESSION)?["reasoning_effort"],
            Value::Null,
            "step b2: the child's prompt bound the parent without the native-child marker"
        );
        assert_eq!(
            subagents(&hub, SESSION)?,
            (json!(1), json!(true)),
            "step d: the parent's subagent count"
        );
    }
    let row = row(&hub, SESSION)?;
    assert_eq!(
        (&row["reasoning_effort"], &row["model"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(waits(&hub)?, vec![wait("self_a", "waiting", false)]);
    Ok(())
}

/// The control for T2: another live process in the terminal proves no parent. Its claim, pin and
/// context are all true, so enrichment keeps them, step (a) admits it and the door admits the
/// prompt (`answered` fails on a refusal); only the pid differs from the parent row's.
#[test]
fn a_prompt_from_another_process_counts_no_subagent() -> Result<()> {
    let parent = Cli::this_process()?;
    let other = OtherCli::spawn()?;
    let hub = grok_parent(parent)?;
    pin_child(&hub, other.cli)?;
    child_links(&hub, other.cli, false)?;
    answered(&hub, &child_prompt(&hub, other.cli))?;
    assert_eq!(subagents(&hub, SESSION)?, (Value::Null, Value::Null));
    Ok(())
}

/// A reused pid proves no parent (security condition C1): the parent row names this pid with a
/// start 10 s earlier than the live process the child truly reports. The child's claim, pin and
/// context are all true, so enrichment keeps them and step (a) admits it; only the start differs
/// from the parent row's.
#[test]
fn a_reused_parent_pid_with_another_start_time_counts_no_subagent() -> Result<()> {
    let child = Cli::this_process()?;
    let earlier = Cli {
        born: child.born - 10.0,
        ..child
    };
    let hub = grok_parent(earlier)?;
    pin_child(&hub, child)?;
    child_links(&hub, child, false)?;
    answered(&hub, &child_prompt(&hub, child))?;
    assert_eq!(subagents(&hub, SESSION)?, (Value::Null, Value::Null));
    Ok(())
}

/// `hook_manager.py:385-389`: a Claude subagent's start and compaction hooks answer with the
/// default response and touch no row.
#[test]
fn a_claude_subagent_boundary_leaves_every_session_as_it_was() -> Result<()> {
    let hub = busy_parent()?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET model = 'parent-model' WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    let before = (row(&hub, SESSION)?, stored(&hub, SESSION)?, waits(&hub)?);
    let by_id = ("agent_id", json!("agent-1"));
    let by_path = (
        "transcript_path",
        json!(format!("{}/{EXTERNAL}/subagents/a.jsonl", hub.project_dir)),
    );
    for (hook_type, name) in [
        ("pre-compact", "PreCompact"),
        ("post-compact", "PostCompact"),
        ("session-start", "SessionStart"),
    ] {
        for (key, value) in [&by_id, &by_path] {
            let start = name == "SessionStart";
            let mut input = json!({
                "session_id": if start { "claude-subagent-1" } else { EXTERNAL },
                "cwd": hub.project_dir,
                "machine_id": HUB,
                "hook_event_name": name,
                "trigger": "auto",
                "source": "startup",
                "model": "child-model",
            });
            input[*key] = value.clone();
            let mut delivery = Delivery::claude(hook_type, EpochScope::Local, input);
            if !start {
                delivery = delivery.header(SESSION);
            }
            assert_eq!(
                answered(&hub, &delivery)?,
                claude_render_for(hook_type, HookResponse::default()),
                "{name} by {key}"
            );
            assert_eq!(
                (row(&hub, SESSION)?, stored(&hub, SESSION)?, waits(&hub)?),
                before,
                "{name} by {key}"
            );
            assert_eq!(
                row(&hub, SESSION)?["model"],
                "parent-model",
                "{name} by {key}"
            );
        }
    }
    let sessions: i64 = admin
        .query_one("SELECT count(*) FROM sessions", &[])?
        .get(0);
    assert_eq!(sessions, 2, "a subagent start registers no session");
    Ok(())
}

/// A rule pass that gives the bound row another external id before it answers.
struct Reassigning {
    pool: Arc<Pool>,
    ran: AtomicBool,
}

impl RuleDriver for Reassigning {
    fn evaluate<'a>(
        &'a self,
        _input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            client
                .execute(
                    "UPDATE sessions SET external_id = 'reassigned' WHERE id = $1::text::uuid",
                    &[&SESSION],
                )
                .await
                .map_err(|_| DriverError::SeamUnavailable)?;
            self.ran.store(true, Ordering::SeqCst);
            allow()
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// Named difference from Python, which writes regardless: a session that stops matching its
/// admitted binding during the delivery takes none of the prompt's writes.
#[test]
fn a_session_reassigned_during_the_delivery_takes_no_prompt_writes() -> Result<()> {
    let hub = busy_parent()?;
    let waits_before = waits(&hub)?;
    let pass = Arc::new(Reassigning {
        pool: Arc::clone(&hub.pool),
        ran: AtomicBool::new(false),
    });
    let outcome = run(&binding(&hub, Parts::with(&pass)), &prompt(&hub))?;
    ensure!(outcome.is_ok(), "{outcome:?}");
    ensure!(
        pass.ran.load(Ordering::SeqCst),
        "the rule pass reassigned the row"
    );
    let row = row(&hub, SESSION)?;
    assert_eq!(row["external_id"], json!("reassigned"));
    assert_eq!(
        (&row["reasoning_effort"], &row["model"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(subagents(&hub, SESSION)?, (json!(2), json!(true)));
    assert_eq!(waits(&hub)?, waits_before);
    Ok(())
}
