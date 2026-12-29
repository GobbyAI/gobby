//! The start-admission door rows (RED 5279): each SessionStart driven through the hook door.
//!
//! The CLI behind a delivery is a live process these rows own: this test process for Claude,
//! and a signed shell named `codex` for a Codex seat.

#[cfg(unix)]
use std::io;
use std::io::Write as _;
#[cfg(unix)]
use std::os::fd::{FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use gobby_core::admission::{PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::capability_signing_key::ensure_capability_signing_key;
use gobby_core::domain_error::DomainError;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::process_identity::process_birth_identity;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::hook_execution::lanes::LaneOverrides;
use gobby_daemon::front_door::hook_execution::session_codex_observations;
use gobby_daemon::hook_deferred_activation::StartupClaimCommit;
use gobby_ingress::adapter_execution::AdapterExecution;
#[cfg(unix)]
use gobby_ingress::adapter_execution::AdapterOutcome;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::StatusWorker;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::SessionLock;
use gobby_sessions::processor::{
    LiveLedger, Processor, ProcessorEvent, ProcessorHost, ProcessorSession, QuotaSignal,
};
use gobby_sessions::variables::StepInstanceMutation;
#[cfg(unix)]
use gobby_terminals::{
    WorkspaceEventScope, WorkspaceOpError, WorkspaceRead, WorkspaceReadPorts,
    WorkspaceReadSelection, WorkspaceReadSnapshot, WorkspaceReadStore,
};
use gobby_test_support::signed_bash::{LaunchDir, launch_dir, link_signed_bash};
use serde_json::{Map, Value, json};
#[cfg(unix)]
use tokio::sync::mpsc;
#[cfg(unix)]
use tokio::time::timeout;
use uuid::Uuid;

#[cfg(unix)]
use crate::hook_execution::chain::OwnerSeen;
use crate::hook_execution::{
    Delivery, ENVELOPE, EXTERNAL, HUB, Hub, NODE, NODE_PROJECT, PROJECT, Parts, Recorder, allow,
    binding, node, run, unverified,
};

const DEPLOYMENT: &str = "26898000-0000-4000-8000-0000000000f1";
const CANONICAL: &str = "26898000-0000-4000-8000-000000000001";
const SIBLING: &str = "26898000-0000-4000-8000-000000000002";
/// A session no row under test may touch.
const OTHER: &str = "26898000-0000-4000-8000-000000000003";
const RUN: &str = "26898000-0000-4000-8000-0000000000a1";

/// A hub whose serve pool holds the write fence, as production's does. Its home is canonical,
/// because a rollout is never read through a symlink.
pub(crate) fn start_hub() -> Result<Hub> {
    let mut hub = Hub::new(Some(HUB))?;
    hub.replace_pool(own_pool(&hub)?.with_fence(WriteFence::new(DEPLOYMENT, 1)));
    hub.home = hub.home.canonicalize()?;
    sql(
        &hub,
        &format!(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('{DEPLOYMENT}', 1, 'synthetic')"
        ),
    )?;
    Ok(hub)
}

/// A new pool over the hub's database. A pool's connections belong to the runtime that opened
/// them, so each runtime needs its own.
fn own_pool(hub: &Hub) -> Result<Pool> {
    Ok(Pool::build(
        hub.database.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-start-lane-test".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?)
}

fn sql(hub: &Hub, statement: &str) -> Result<()> {
    Ok(connect_readwrite_without_grant(hub.database.url())?.batch_execute(statement)?)
}

/// One whole row as JSON, or `None` when it is gone.
fn row(hub: &Hub, table: &str, key: &str, value: &str) -> Result<Option<Value>> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let query = format!("SELECT to_jsonb(t) FROM {table} t WHERE {key}::text = $1");
    Ok(admin.query_opt(&query, &[&value])?.map(|row| row.get(0)))
}

fn session(hub: &Hub, id: &str) -> Result<Value> {
    row(hub, "sessions", "id", id)?.with_context(|| format!("session {id} exists"))
}

/// The session stored for the thread `external`.
pub(crate) fn thread(hub: &Hub, external: &str) -> Result<Option<Value>> {
    row(hub, "sessions", "external_id", external)
}

fn variables(hub: &Hub, id: &str) -> Result<Value> {
    Ok(row(hub, "session_variables", "session_id", id)?
        .map_or(Value::Null, |row| row["variables"].clone()))
}

/// A process standing as the CLI behind a hook.
#[derive(Clone, Copy)]
pub(crate) struct Cli {
    pid: u32,
    born: f64,
}

impl Cli {
    fn of(pid: u32) -> Result<Self> {
        let birth = process_birth_identity(pid).context("the CLI process is live")?;
        Ok(Self {
            pid,
            born: birth.created_at,
        })
    }

    /// A live CLI that stays this test process's own. The door runs in this process, so its pid
    /// is the daemon's, and the claim gate never proves a daemon (session_claim.rs `claimant`).
    /// One `/bin/cat` per process stands in, alive while its held stdin stays open.
    pub(crate) fn own() -> Result<Self> {
        static OWN: OnceLock<Child> = OnceLock::new();
        let child = match OWN.get() {
            Some(child) => child,
            None => {
                let child = Command::new("/bin/cat").stdin(Stdio::piped()).spawn()?;
                OWN.get_or_init(|| child)
            }
        };
        Self::of(child.id())
    }

    /// A CLI that has exited, so its stored identity is provably dead.
    fn ended() -> Result<Self> {
        let mut child = Command::new("/bin/cat").stdin(Stdio::piped()).spawn()?;
        let cli = Self::of(child.id());
        drop(child.stdin.take());
        child.wait()?;
        cli
    }

    pub(crate) fn peer(self) -> VerifiedSocketPeer {
        let start = ProcessStart::from_unix_micros((self.born * 1e6).round() as i64);
        let claimant = PeerClaimant::Cli {
            parent_pid: self.pid,
            cli_pid: self.pid,
            start,
        };
        VerifiedSocketPeer::new(self.pid, start, Some(claimant))
    }

    /// The terminal context of a session this CLI owns.
    pub(crate) fn context(self) -> Value {
        json!({"parent_pid": self.pid, "parent_create_time": self.born})
    }

    /// Stores a terminal session this CLI owns.
    fn stores(self, hub: &Hub, source: &str, id: &str, external: &str, status: &str) -> Result<()> {
        let context = self.context();
        sql(
            hub,
            &format!(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                    session_type, terminal_context)
                 VALUES ('{id}', '{external}', '{HUB}', '{source}', '{PROJECT}', '{status}',
                    'terminal', '{context}')"
            ),
        )
    }
}

/// Makes `id` the session of a running agent run.
fn spawned(hub: &Hub, id: &str, provider: &str) -> Result<()> {
    sql(
        hub,
        &format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                status, prompt)
             VALUES ('{RUN}', '{HUB}', '{id}', '{id}', '{provider}', 'running', 'fixture');
             UPDATE sessions SET agent_run_id = '{RUN}', agent_depth = 1 WHERE id = '{id}'"
        ),
    )
}

/// A `SessionStart` in `mode` from `cli`, with `extra` laid over the payload.
pub(super) fn start(hub: &Hub, cli: Cli, mode: &str, extra: Value) -> Delivery {
    let mut input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "SessionStart",
        "source": mode,
        "terminal_context": cli.context(),
    });
    if let (Some(input), Value::Object(extra)) = (input.as_object_mut(), extra) {
        input.extend(extra);
    }
    Delivery::claude("session-start", EpochScope::Local, input)
        .peer(Some(cli.peer()))
        .hub_key()
        .envelope(ENVELOPE)
}

/// The rendered answer to a delivery the door accepted.
fn answer(hub: &Hub, delivery: &Delivery) -> Result<String> {
    answer_with(hub, delivery, None)
}

/// [`answer`], with `lanes` in place of the parts other lanes own.
fn answer_with(
    hub: &Hub,
    delivery: &Delivery,
    lanes: Option<Arc<dyn LaneOverrides>>,
) -> Result<String> {
    let pass = Recorder::new(allow);
    // Serve binds the Codex observations over the user's home; a Codex hook is refused without.
    let parts = Parts {
        lanes,
        codex: Some(session_codex_observations(Some(hub.home.as_path()))),
        ..Parts::with(&pass)
    };
    let outcome = run(&binding(hub, parts), delivery)?
        .map_err(|error| anyhow::anyhow!("the door refused: {error:?}"))?;
    Ok(Value::Object(outcome.response).to_string())
}

/// Parts whose rule pass runs the hub's session activation, as serve builds it.
fn activating(pass: &Arc<Recorder>) -> Parts {
    Parts {
        activation: true,
        ..Parts::with(pass)
    }
}

/// [`answer`], through a door that runs the hub's session activation.
fn activated(hub: &Hub, delivery: &Delivery) -> Result<String> {
    let pass = Recorder::new(allow);
    let outcome = run(&binding(hub, activating(&pass)), delivery)?
        .map_err(|error| anyhow::anyhow!("the door refused: {error:?}"))?;
    Ok(Value::Object(outcome.response).to_string())
}

#[test]
fn session_start_resolves_the_reported_model_in_its_provider_catalog() -> Result<()> {
    for (reported, expected) in [
        ("unknown-model", "unknown-model"),
        ("unknown", "original-model"),
        (" fixturealias ", "fixture-model-1"),
    ] {
        let hub = start_hub()?;
        let cli = Cli::own()?;
        cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
        sql(
            &hub,
            &format!(
                r#"UPDATE sessions SET model = 'original-model' WHERE id = '{CANONICAL}';
                   INSERT INTO provider_model_capabilities
                     (provider, canonical_model, display_name, aliases, generation, provenance)
                   VALUES ('codex', 'other-model-1', 'Other', '["fixturealias","unknown"]', 1, '{{}}'),
                          ('claude', 'fixture-model-1', 'Fixture', '["fixturealias"]', 1, '{{}}')"#
            ),
        )?;
        answer(
            &hub,
            &start(&hub, cli, "startup", json!({"model": reported})),
        )?;
        assert_eq!(session(&hub, CANONICAL)?["model"], expected, "{reported}");
    }
    Ok(())
}

/// The transcript Claude writes for `EXTERNAL` in the project.
fn claude_transcript(hub: &Hub) -> Result<PathBuf> {
    let project: String = hub
        .project_dir
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    written(
        hub.home
            .join(".claude/projects")
            .join(project)
            .join(format!("{EXTERNAL}.jsonl")),
    )
}

/// `path`, holding one empty record.
fn written(path: PathBuf) -> Result<PathBuf> {
    std::fs::create_dir_all(path.parent().context("a transcript folder")?)?;
    std::fs::write(&path, "{}\n")?;
    Ok(path)
}

/// A refused Claude start answers a bare continue, its `reason` unrendered, as Python's does:
/// the block (_session_start/flow.py:264-265) meets a session-start contract with no decision
/// style (adapters/claude_contract.py:38, :44-49), and adapters/claude_code.py renders a reason
/// only for a top-level block. The refusal shows in what the start stored. `reason` names the
/// refusal the row expects only to label a failure: no answer carries it, so it asserts nothing.
fn assert_bare_refusal(answer: &str, reason: &str) {
    let answer: Value = serde_json::from_str(answer).expect("the answer is JSON");
    assert_eq!(answer, json!({"continue": true}), "refused with {reason:?}");
}

fn assert_refused(answer: &str, reason: &str) {
    assert!(answer.contains(reason), "expected {reason:?} in {answer}");
}

/// Points the thread's stored row at its Claude transcript. The compaction reader opens only a
/// stored row's transcript, found by the thread (lanes/compaction/reader.rs), never a path a
/// payload names; without one a held compact start is never replayed.
fn transcribed(hub: &Hub) -> Result<()> {
    let transcript = claude_transcript(hub)?;
    sql(
        hub,
        &format!(
            "UPDATE sessions SET transcript_path = '{}' WHERE external_id = '{EXTERNAL}'",
            transcript.display()
        ),
    )
}

/// What a settled compact start left: the answer Claude got for the start, the sessions whose
/// activation the status worker announced, and the CLI that compacted.
struct Compacted {
    answer: String,
    activated: Vec<String>,
    cli: Cli,
}

/// A compact start of `cli` through one door, settled as Claude settles it.
///
/// The door holds a compact Claude start and answers it bare (gingress pipeline/compaction.rs
/// `route_in_project`; pipeline/ordering.rs returns the held default). Its hold is in memory on
/// that door, so every delivery here goes through one binding. Once the start is held, the
/// transcript gains a compact boundary, and the next hook of the session finds it and replays
/// the start ahead of itself. Every compact row runs through here, so the rows where the start
/// revives `CANONICAL` (the ghost and parent rows) witness the replay that the refusal rows'
/// unchanged storage rests on.
///
/// The replaying hook is admitted activity in its own right, and writes the thread's row by
/// itself: it fills the terminal context's `cwd` and `parent_name`, touches `updated_at` and
/// `last_activity`, and brings an expired row no live CLI holds back to active, announcing that
/// as the start would (gsessions register.rs:621, sink :656-660). So a refusal row names the
/// revive it expects exactly, and the compact mark only the start consumes is the witness that
/// tells a revived row from a refused one ([`assert_compact_activated`]).
fn compact(hub: &Hub, cli: Cli, extra: Value) -> Result<Compacted> {
    let stored = thread(hub, EXTERNAL)?.context("the thread has a stored row")?;
    let transcript = stored["transcript_path"]
        .as_str()
        .map(PathBuf::from)
        .context("the thread's row names its transcript (transcribed)")?;
    // Claude compacts a thread its CLI started, and that startup pinned the CLI. Without the pin
    // the claim gate refuses the replaying hook before any scan (gingress sessions/cli_claim.rs,
    // `StartupUnpinned`), and the start stays held. Pins are not session rows, so no row's
    // `before` sees this.
    sql(
        hub,
        &format!(
            "INSERT INTO session_startup_marks
                (machine_id, source, external_id, cli_pid, cli_create_time)
             VALUES ('{HUB}', 'claude', '{EXTERNAL}', {}, {})",
            cli.pid, cli.born
        ),
    )?;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&sent);
    let worker = StatusWorker(Arc::new(move |op: &'static str, params: Value| {
        if let Ok(mut seen) = seen.lock() {
            seen.push((op, params));
        }
    }));
    let pass = Recorder::new(allow);
    let door = binding(
        hub,
        Parts {
            status: Some(Arc::new(worker)),
            ..Parts::with(&pass)
        },
    );
    let mut payload = json!({"transcript_path": transcript});
    if let (Some(payload), Value::Object(extra)) = (payload.as_object_mut(), extra) {
        payload.extend(extra);
    }
    let held = run(&door, &start(hub, cli, "compact", payload))?
        .map_err(|error| anyhow::anyhow!("the door refused: {error:?}"))?;
    let boundary = json!({
        "type": "system",
        "subtype": "compact_boundary",
        "uuid": "b1",
        "timestamp": Utc::now().to_rfc3339(),
    });
    let mut file = std::fs::OpenOptions::new().append(true).open(&transcript)?;
    writeln!(file, "{boundary}")?;
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "PostToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": "README.md"},
        "tool_response": {},
        "transcript_path": transcript,
    });
    let next = Delivery::claude("post-tool-use", EpochScope::Local, input)
        .peer(Some(cli.peer()))
        .hub_key()
        .envelope(ENVELOPE);
    // A refused hook never reaches the scan, so the start would stay held: each call proves the
    // replaying hook was admitted. Its answer is not what a row asks about.
    run(&door, &next)?
        .map_err(|error| anyhow::anyhow!("the replaying hook was refused: {error:?}"))?;
    let sent = sent
        .lock()
        .map_err(|_| anyhow::anyhow!("a poisoned recorder"))?;
    let activated = sent
        .iter()
        .filter(|(op, params)| {
            *op == "communications.session_status_transition" && params["status"] == "active"
        })
        .filter_map(|(_, params)| params["session_id"].as_str().map(str::to_owned))
        .collect();
    Ok(Compacted {
        answer: Value::Object(held.response).to_string(),
        activated,
        cli,
    })
}

/// `row` without what the admitted replaying hook of `cli` writes by itself ([`compact`]): the
/// terminal context's `cwd` and `parent_name` (gingress sessions/terminal_context.rs, written
/// by gsessions hook_rows.rs `BACKFILL_TERMINAL_CONTEXT`), `updated_at`, `last_activity`, and
/// the status of a row `stored` expired, which that hook's activity revives (gsessions
/// register.rs `revive_terminal_row`). Where `stored` names another CLI, the backfill writes
/// every key once one differs (hook_rows/terminal_backfill.rs), so the identity goes as well.
/// Everything else the start owns stays: the thread, the binding, and the startup columns.
fn start_owned(stored: &Value, cli: Cli, mut row: Value) -> Value {
    let foreign = stored["terminal_context"]["parent_pid"] != json!(cli.pid);
    if let Some(row) = row.as_object_mut() {
        row.remove("updated_at");
        row.remove("last_activity");
        if stored["status"] == "expired" {
            row.remove("status");
        }
        if let Some(Value::Object(context)) = row.get_mut("terminal_context") {
            context.remove("cwd");
            context.remove("parent_name");
            if foreign {
                context.remove("parent_pid");
                context.remove("parent_create_time");
            }
        }
    }
    row
}

/// A refused compact start: Claude got a bare continue, the only activations announced are
/// exactly `revived`, the replaying hook's own revive of a row stored expired (see each row),
/// and every row holds what the start owns ([`start_owned`]) as it was `before`.
fn assert_compact_refused(
    compacted: &Compacted,
    reason: &str,
    revived: &[&str],
    before: &[Value],
    after: &[Value],
) {
    assert_bare_refusal(&compacted.answer, reason);
    assert_eq!(
        compacted.activated, revived,
        "a refused start activates nothing; only the replaying hook's revive is announced"
    );
    assert_eq!(after.len(), before.len());
    for (stored, row) in before.iter().zip(after) {
        assert_eq!(
            start_owned(stored, compacted.cli, row.clone()),
            start_owned(stored, compacted.cli, stored.clone()),
            "no row is claimed or revived"
        );
    }
}

/// A compact start that brought `CANONICAL` back announced its activation and consumed its
/// compact mark. Only the start consumes the mark (gsessions hook_rows/start_refresh.rs
/// `COMPACT_MARKER`); the replaying hook's revive leaves it (register.rs
/// `revive_terminal_row`).
fn assert_compact_activated(hub: &Hub, compacted: &Compacted) -> Result<()> {
    assert!(
        compacted.activated.iter().any(|id| id == CANONICAL),
        "the activation is announced: {:?}",
        compacted.activated
    );
    assert_eq!(
        variables(hub, CANONICAL)?.get("handoff_source"),
        None,
        "the start consumed the compact mark"
    );
    Ok(())
}

/// R1 (S18a): two sessions waiting on one CLI leave a compact start with no one owner.
#[test]
fn an_ambiguous_compact_identity_is_refused() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, "compacted-1", "awaiting_handoff")?;
    cli.stores(&hub, "claude", SIBLING, "compacted-2", "awaiting_handoff")?;
    // The thread's earlier row, of a CLI that has exited, holds the transcript the replay reads;
    // its terminal identity is not this CLI's, so it is no compact candidate. The startup pin
    // `compact` seeds names this CLI on purpose: the claim is satisfied, so admission's
    // terminal-identity check is what the row tests.
    Cli::ended()?.stores(&hub, "claude", OTHER, EXTERNAL, "expired")?;
    transcribed(&hub)?;
    let stored = || -> Result<_> {
        Ok([
            session(&hub, CANONICAL)?,
            session(&hub, SIBLING)?,
            session(&hub, OTHER)?,
        ])
    };
    let before = stored()?;
    let compacted = compact(&hub, cli, json!({}))?;
    assert_compact_refused(
        &compacted,
        "Compact restart terminal identity matches multiple persisted sessions.",
        &[],
        &before,
        &stored()?,
    );
    Ok(())
}

/// R2 (S18b): a compact start from another process than the stored one is refused.
#[test]
fn a_compact_start_from_another_process_is_refused() -> Result<()> {
    let hub = start_hub()?;
    // The row's terminal context names an ended CLI, while the startup pin `compact` seeds
    // names the compacting one on purpose: the claim is satisfied, so admission's
    // terminal-identity check is what the row tests.
    Cli::ended()?.stores(&hub, "claude", CANONICAL, EXTERNAL, "expired")?;
    hub.variables(CANONICAL, &json!({"handoff_source": "compact"}))?;
    transcribed(&hub)?;
    let before = session(&hub, CANONICAL)?;
    let compacted = compact(&hub, Cli::own()?, json!({}))?;
    // The row is stored expired and no live CLI holds it, so the replaying hook revives it by
    // itself and announces that (gsessions register.rs:621, sink :656-660): exactly that
    // announcement, and nothing of the start's.
    assert_compact_refused(
        &compacted,
        "Compact restart terminal identity does not match the persisted session.",
        &[CANONICAL],
        &[before],
        &[session(&hub, CANONICAL)?],
    );
    // Only the start consumes the mark; the replaying hook's revive leaves it.
    assert_eq!(
        variables(&hub, CANONICAL)?["handoff_source"],
        "compact",
        "a refused start leaves the compact mark"
    );
    Ok(())
}

/// R4 (S20): a live sibling that did work on the same CLI conflicts with the compacted row.
#[test]
fn a_populated_sibling_refuses_the_compact_start() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "expired")?;
    hub.variables(CANONICAL, &json!({"handoff_source": "compact"}))?;
    cli.stores(&hub, "claude", SIBLING, "sibling", "active")?;
    sql(
        &hub,
        &format!("UPDATE sessions SET turn_count = 1 WHERE id = '{SIBLING}'"),
    )?;
    transcribed(&hub)?;
    let before = [session(&hub, CANONICAL)?, session(&hub, SIBLING)?];
    let compacted = compact(&hub, cli, json!({}))?;
    // The live sibling holds the CLI, so the replaying hook revives nothing (gsessions
    // register.rs `live_cli_holder`) and no activation is announced.
    assert_compact_refused(
        &compacted,
        "compact_identity_conflict: Compact session identity conflicts with populated or \
         retained terminal rows.",
        &[],
        &before,
        &[session(&hub, CANONICAL)?, session(&hub, SIBLING)?],
    );
    assert_eq!(
        variables(&hub, CANONICAL)?["handoff_source"],
        "compact",
        "a refused start leaves the compact mark"
    );
    Ok(())
}

/// R4 (S20): an expired row with no compact mark is not brought back.
#[test]
fn an_expired_row_without_a_compact_mark_is_refused() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "expired")?;
    transcribed(&hub)?;
    let before = session(&hub, CANONICAL)?;
    let compacted = compact(&hub, cli, json!({}))?;
    // The row is stored expired and nothing else holds the CLI, so the replaying hook revives it
    // by itself and announces that (gsessions register.rs:621, sink :656-660): exactly that
    // announcement, and nothing of the start's.
    assert_compact_refused(
        &compacted,
        "compact_identity_reconciliation_failed: Compact session activity reconciliation failed.",
        &[CANONICAL],
        &[before],
        &[session(&hub, CANONICAL)?],
    );
    Ok(())
}

/// R4 (S20): a deleted row still answers the lookup by thread, and stays deleted.
#[test]
fn a_deleted_row_refuses_the_compact_start() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "deleted")?;
    transcribed(&hub)?;
    let before = session(&hub, CANONICAL)?;
    let compacted = compact(&hub, cli, json!({}))?;
    assert_compact_refused(
        &compacted,
        &format!("session_deleted: Compact session {CANONICAL} is deleted."),
        &[],
        &[before],
        &[session(&hub, CANONICAL)?],
    );
    Ok(())
}

/// R5 (S5): an empty sibling the compaction left behind is deleted, the row comes back, and its
/// status transition reaches the communications worker (session_activity.py:185).
#[test]
fn a_compact_start_deletes_its_empty_ghost() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "expired")?;
    let carried = json!([["fixture", "waiting context"]]);
    hub.variables(
        CANONICAL,
        &json!({"handoff_source": "compact", "_carried_context": carried}),
    )?;
    cli.stores(&hub, "claude", SIBLING, "ghost", "active")?;
    transcribed(&hub)?;
    let compacted = compact(&hub, cli, json!({}))?;
    assert_compact_activated(&hub, &compacted)?;
    assert_eq!(session(&hub, CANONICAL)?["status"], "active");
    assert_eq!(row(&hub, "sessions", "id", SIBLING)?, None);
    assert_eq!(variables(&hub, CANONICAL)?["_carried_context"], carried);
    Ok(())
}

#[test]
fn a_held_claude_start_preserves_the_saved_pane_link() -> Result<()> {
    for holder in [Some(CANONICAL), None] {
        let hub = start_hub()?;
        let cli = Cli::own()?;
        cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "expired")?;
        hub.variables(CANONICAL, &json!({"handoff_source": "compact"}))?;
        transcribed(&hub)?;

        let mut context = cli.context();
        context["gobby_terminal_id"] = json!(SIBLING);
        context["gobby_pane_ref"] = json!("original-pane");
        let mut client = connect_readwrite_without_grant(hub.database.url())?;
        client.execute(
            "UPDATE sessions SET terminal_context = $1 WHERE id = $2::text::uuid",
            &[&context, &CANONICAL],
        )?;
        // The live pane has no shell process to prove. A context-only link is still a wake target.
        client.execute(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                                    project_id, session_id, locator, locator_key, host_epoch)
             VALUES ($1::text::uuid, 'native', 'gobby', 'live', 'fixture-pane', $2::text::uuid,
                     $3::text::uuid, $4::text::uuid, '{\"host_terminal_id\":\"fixture-pane\"}',
                     'fixture-pane', 'fixture-epoch')",
            &[&SIBLING, &HUB, &PROJECT, &holder],
        )?;
        drop(client);

        let compacted = compact(&hub, cli, json!({"terminal_context": context.clone()}))?;
        assert_compact_activated(&hub, &compacted)?;
        let after = session(&hub, CANONICAL)?;
        assert_eq!(after["status"], "active");
        let pane = row(&hub, "terminals", "id", SIBLING)?.context("the original pane exists")?;
        assert_eq!(pane["session_id"], json!(holder));
        for key in [
            "gobby_terminal_id",
            "gobby_pane_ref",
            "parent_pid",
            "parent_create_time",
        ] {
            assert_eq!(
                after["terminal_context"][key], context[key],
                "{key}, holder {holder:?}"
            );
        }
    }
    Ok(())
}

/// R5 (S5, security C2): the ghost delete stays inside the admitted machine and project. Empty
/// ghost-shaped rows of the same CLI on another machine, or in another project, survive the
/// compact start. Python's scan is keyed by machine alone (session_activity.py:91-209); the
/// project scope is a named difference.
#[test]
fn a_compact_start_spares_ghosts_outside_its_scope() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "expired")?;
    hub.variables(CANONICAL, &json!({"handoff_source": "compact"}))?;
    cli.stores(&hub, "claude", SIBLING, "ghost-node", "active")?;
    cli.stores(&hub, "claude", OTHER, "ghost-project", "active")?;
    sql(
        &hub,
        &format!(
            "UPDATE sessions SET machine_id = '{NODE}' WHERE id = '{SIBLING}';
             UPDATE sessions SET project_id = '{NODE_PROJECT}' WHERE id = '{OTHER}'"
        ),
    )?;
    transcribed(&hub)?;
    let (node, project) = (session(&hub, SIBLING)?, session(&hub, OTHER)?);
    assert_compact_activated(&hub, &compact(&hub, cli, json!({}))?)?;
    assert_eq!(
        session(&hub, SIBLING)?,
        node,
        "another machine's row survives"
    );
    assert_eq!(
        session(&hub, OTHER)?,
        project,
        "another project's row survives"
    );
    assert_eq!(session(&hub, CANONICAL)?["status"], "active");
    Ok(())
}

/// R6 (S21): a resume of a session whose own CLI still runs elsewhere is refused.
#[test]
fn an_ineligible_resume_is_refused() -> Result<()> {
    let hub = start_hub()?;
    let other = Seat::launch(&hub)?;
    other
        .cli
        .stores(&hub, "claude", CANONICAL, EXTERNAL, "expired")?;
    let before = session(&hub, CANONICAL)?;
    let answer = answer(&hub, &start(&hub, Cli::own()?, "resume", json!({})))?;
    assert_refused(
        &answer,
        &format!("Session {CANONICAL} is ineligible for explicit resume"),
    );
    assert_eq!(session(&hub, CANONICAL)?, before);
    Ok(())
}

/// R8 (S3, S9, S10): the start adopts its CLI's own row and settles it.
#[test]
fn a_start_adopts_the_row_its_cli_owns() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "paused")?;
    let transcript = claude_transcript(&hub)?;
    let reported = json!({"transcript_path": transcript});
    answer(&hub, &start(&hub, cli, "startup", reported))?;
    let adopted = session(&hub, CANONICAL)?;
    assert_eq!(adopted["status"], "active");
    assert_eq!(adopted["transcript_path"], json!(transcript));
    assert_eq!(adopted["terminal_context"]["parent_pid"], cli.pid);
    assert_eq!(variables(&hub, CANONICAL)?["parent_turn_seq"], 0);
    Ok(())
}

/// R8 (S10): the start adds what it newly knows of the terminal and keeps the rest.
#[test]
fn a_start_backfills_the_terminal_context() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
    sql(
        &hub,
        &format!(
            "UPDATE sessions SET terminal_context = terminal_context || '{{\"term_program\": \"kept\"}}'
             WHERE id = '{CANONICAL}'"
        ),
    )?;
    let mut reported = cli.context();
    reported["tty"] = json!("/dev/ttys998");
    let reported = json!({"terminal_context": reported});
    answer(&hub, &start(&hub, cli, "startup", reported))?;
    let context = &session(&hub, CANONICAL)?["terminal_context"];
    assert_eq!(context["tty"], "/dev/ttys998");
    assert_eq!(context["term_program"], "kept");
    assert_eq!(context["parent_pid"], cli.pid);
    Ok(())
}

/// R12 (SM4): a start marks the code index available only when the project has symbols.
#[test]
fn a_start_marks_an_indexed_project() -> Result<()> {
    for (symbols, expected) in [(4, json!(true)), (0, Value::Null)] {
        let hub = start_hub()?;
        let cli = Cli::own()?;
        sql(
            &hub,
            &format!(
                "INSERT INTO code_indexed_projects (id) VALUES ('{PROJECT}');
                 INSERT INTO code_indexed_project_states
                     (machine_id, project_id, root_path, total_symbols)
                 VALUES ('{HUB}', '{PROJECT}', '/fixture/project', {symbols})"
            ),
        )?;
        cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
        answer(&hub, &start(&hub, cli, "startup", json!({})))?;
        let stored = variables(&hub, CANONICAL)?;
        assert_eq!(stored["code_index_available"], expected, "{symbols}");
        assert_eq!(stored["parent_turn_seq"], 0, "the start was prepared");
    }
    Ok(())
}

/// R12 (SM8): a fresh start retires the session its CLI ran before, and no other CLI's. A
/// fresh startup is deferred to the first work prompt (GREEN session_start/admission.rs:396-405
/// `record_deferral`, as Python defers it), so the row sends that prompt before it looks.
#[test]
fn a_fresh_start_expires_the_session_its_cli_ran_before() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    let other = Seat::launch(&hub)?;
    cli.stores(&hub, "claude", CANONICAL, "earlier", "active")?;
    other
        .cli
        .stores(&hub, "claude", SIBLING, "elsewhere", "active")?;
    answer(&hub, &start(&hub, cli, "startup", json!({})))?;
    // The new session has no row yet, so its first prompt carries no session header. ghook
    // sends a prompt's terminal context as it sends a start's (ghook terminal_context.rs
    // `enabled_for_hook`).
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "Summarise the open tasks in this project.",
        "terminal_context": cli.context(),
    });
    let prompt = Delivery::claude("user-prompt-submit", EpochScope::Local, input)
        .peer(Some(cli.peer()))
        .hub_key()
        .envelope(ENVELOPE);
    answer_with(&hub, &prompt, Some(Arc::new(Ports { processor: None })))?;
    let started = thread(&hub, EXTERNAL)?.context("the start is registered")?;
    assert_eq!(started["status"], "active");
    assert_eq!(session(&hub, CANONICAL)?["status"], "expired");
    let stored = variables(&hub, CANONICAL)?;
    assert_eq!(
        stored["contested_terminal_expiry"]["cause"],
        "context_reuse"
    );
    assert_eq!(session(&hub, SIBLING)?["status"], "active");
    Ok(())
}

/// A live process with a controlling terminal of its own: the shell of a pane, and its CLI.
#[cfg(unix)]
struct Pane {
    child: Child,
    cli: Cli,
    started: f64,
    _controller: OwnedFd,
}

#[cfg(unix)]
impl Pane {
    fn launch() -> Result<Self> {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: the descriptors are output parameters and the optional pointers may be null.
        let opened = unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if opened < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: openpty succeeded and both file descriptors are newly owned.
        let (controller, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let mut command = Command::new("/bin/sleep");
        command.arg("120").stdin(Stdio::from(slave));
        // SAFETY: the child only sets its session and controlling terminal; neither call
        // touches the parent's memory or locks.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        let started = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        Ok(Self {
            cli: Cli::of(child.id())?,
            child,
            started,
            _controller: controller,
        })
    }
}

#[cfg(unix)]
impl Drop for Pane {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// R12 (SM1): a start binds the terminal its CLI runs in.
#[test]
#[cfg(unix)]
fn a_start_binds_the_terminal_its_cli_runs_in() -> Result<()> {
    let hub = start_hub()?;
    let pane = Pane::launch()?;
    let process = json!({"pgid": pane.child.id(), "start_time": pane.started});
    sql(
        &hub,
        &format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                project_id, locator, locator_key, host_epoch, process)
             VALUES ('{SIBLING}', 'native', 'gobby', 'live', 'fixture', '{HUB}', '{PROJECT}',
                '{{\"pane\": \"fixture\"}}', 'fixture', 'fixture', '{process}')"
        ),
    )?;
    pane.cli
        .stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
    let mut reported = pane.cli.context();
    reported["gobby_terminal_id"] = json!(SIBLING);
    let reported = json!({"terminal_context": reported});
    answer(&hub, &start(&hub, pane.cli, "startup", reported))?;
    let terminal = row(&hub, "terminals", "id", SIBLING)?.context("the terminal exists")?;
    assert_eq!(terminal["session_id"], CANONICAL);
    let context = &session(&hub, CANONICAL)?["terminal_context"];
    assert_eq!(context["gobby_terminal_id"], SIBLING);
    Ok(())
}

/// R12 (SM2, security C4): a start that names a terminal it cannot prove forgets it, keeps its
/// CLI, and writes nothing to that terminal: neither one no row holds nor a live one another
/// session's CLI runs in.
#[test]
fn a_start_forgets_a_terminal_it_cannot_bind() -> Result<()> {
    for held in [false, true] {
        let hub = start_hub()?;
        let cli = Cli::own()?;
        cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
        if held {
            let other = Cli::ended()?;
            other.stores(&hub, "claude", OTHER, "another-thread", "active")?;
            let process = json!({"pgid": other.pid, "start_time": other.born});
            sql(
                &hub,
                &format!(
                    "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                        project_id, locator, locator_key, host_epoch, process, session_id)
                     VALUES ('{SIBLING}', 'native', 'gobby', 'live', 'fixture', '{HUB}',
                        '{PROJECT}', '{{\"pane\": \"fixture\"}}', 'fixture', 'fixture',
                        '{process}', '{OTHER}')"
                ),
            )?;
        }
        let mut reported = cli.context();
        reported["gobby_terminal_id"] = json!(SIBLING);
        sql(
            &hub,
            &format!(
                "UPDATE sessions SET terminal_context = '{reported}' WHERE id = '{CANONICAL}'"
            ),
        )?;
        let terminal = row(&hub, "terminals", "id", SIBLING)?;
        let other = row(&hub, "sessions", "id", OTHER)?;
        let reported = json!({"terminal_context": reported});
        answer(&hub, &start(&hub, cli, "startup", reported))?;
        assert_eq!(
            row(&hub, "terminals", "id", SIBLING)?,
            terminal,
            "held {held}"
        );
        assert_eq!(row(&hub, "sessions", "id", OTHER)?, other, "held {held}");
        let context = &session(&hub, CANONICAL)?["terminal_context"];
        assert_eq!(context.get("gobby_terminal_id"), None, "held {held}");
        assert_eq!(context["parent_pid"], cli.pid);
    }
    Ok(())
}

/// The pane `SIBLING`, whose process is `pane`'s shell, bound to `holder` when one is named.
#[cfg(unix)]
fn pane_terminal(hub: &Hub, pane: &Pane, holder: Option<&str>) -> Result<()> {
    let process = json!({"pgid": pane.child.id(), "start_time": pane.started});
    let holder = holder.map_or("NULL".to_owned(), |id| format!("'{id}'"));
    sql(
        hub,
        &format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                project_id, locator, locator_key, host_epoch, process, session_id)
             VALUES ('{SIBLING}', 'native', 'gobby', 'live', 'fixture', '{HUB}', '{PROJECT}',
                '{{\"pane\": \"fixture\"}}', 'fixture', 'fixture', '{process}', {holder})"
        ),
    )
}

/// `cli`'s terminal context, naming the pane `SIBLING`.
#[cfg(unix)]
fn on_pane(cli: Cli) -> Value {
    let mut context = cli.context();
    context["gobby_terminal_id"] = json!(SIBLING);
    context
}

/// Stores `id` as a terminal session of `cli`'s, with `context` as its terminal context.
#[cfg(unix)]
fn stored_on(
    hub: &Hub,
    cli: Cli,
    id: &str,
    external: &str,
    status: &str,
    context: &Value,
) -> Result<()> {
    cli.stores(hub, "claude", id, external, status)?;
    sql(
        hub,
        &format!("UPDATE sessions SET terminal_context = '{context}' WHERE id = '{id}'"),
    )
}

/// The door's outcome for `delivery`, and the session its rule pass ran bound to, if one ran.
#[cfg(unix)]
fn ruled(hub: &Hub, delivery: &Delivery) -> Result<(AdapterOutcome, Option<String>)> {
    let pass = Recorder::new(allow);
    let parts = Parts {
        codex: Some(session_codex_observations(Some(hub.home.as_path()))),
        ..Parts::with(&pass)
    };
    let outcome = run(&binding(hub, parts), delivery)?
        .map_err(|error| anyhow::anyhow!("the door refused: {error:?}"))?;
    let bound = pass
        .seen()
        .and_then(|seen| seen.session_id)
        .map(|id| id.to_string());
    Ok((outcome, bound))
}

/// Asserts that the start over the row `CANONICAL` was not blocked and ran its rules bound to it.
#[cfg(unix)]
fn assert_ruled(outcome: &AdapterOutcome, bound: Option<&str>) {
    assert_eq!(
        bound,
        Some(CANONICAL),
        "the start's rules run bound to its row: {:?}",
        outcome.response
    );
}

/// B1 (RED 5376, FAIL at RED on the Block). A CLI's startup over its own expired row, whose
/// variables were already deleted, is not blocked: its rules run bound to the row, the default
/// agent is activated with its variables, and the pane its CLI runs in is bound to the row. At
/// the end of the start the row is still expired and no credential was returned. The activation
/// mark is not asserted: the later reconcile refuses an expired row by design
/// (hook_activation_reconcile.rs). Active control: `a_start_binds_the_terminal_its_cli_runs_in`.
#[test]
#[cfg(unix)]
fn a_startup_over_its_own_expired_row_binds_activates_and_runs_its_rules() -> Result<()> {
    const AGENT: &str = "fixture-expired-start-agent";
    const DEFINITION: &str = "26898000-0000-4000-8000-0000000000d2";
    let hub = start_hub()?;
    ensure_capability_signing_key(&hub.home)?;
    let pane = Pane::launch()?;
    pane_terminal(&hub, &pane, None)?;
    stored_on(
        &hub,
        pane.cli,
        CANONICAL,
        EXTERNAL,
        "expired",
        &on_pane(pane.cli),
    )?;
    sql(
        &hub,
        &format!(
            r#"DELETE FROM session_variables WHERE session_id = '{CANONICAL}';
               INSERT INTO agent_definitions (id, name, project_id, enabled, definition_json, source)
               VALUES ('{DEFINITION}', '{AGENT}', NULL, true,
                 '{{"provider": "inherit", "surfaces": ["persona"],
                    "prompts": {{"persona": "Synthetic persona."}},
                    "workflows": {{"rule_selectors": {{}}}}}}',
                 'custom');
               INSERT INTO config_store (key, value) VALUES ('default_agent', '"{AGENT}"')"#
        ),
    )?;
    let reported = json!({"terminal_context": on_pane(pane.cli)});
    let (outcome, bound) = ruled(&hub, &start(&hub, pane.cli, "startup", reported))?;
    assert_ruled(&outcome, bound.as_deref());
    let stored = variables(&hub, CANONICAL)?;
    assert_eq!(stored["_agent_type"], AGENT, "{stored}");
    assert!(stored["_agent_definition_hash"].is_string(), "{stored}");
    assert_eq!(session(&hub, CANONICAL)?["status"], "expired");
    assert_eq!(outcome.credential, None, "an expired row mints nothing");
    let terminal = row(&hub, "terminals", "id", SIBLING)?.context("the terminal exists")?;
    assert_eq!(terminal["session_id"], CANONICAL);
    Ok(())
}

/// L1 (RED 5376, FAIL at RED on the Block). A startup over its own expired row never takes a pane
/// whose holder is another live session with its CLI running: the holder keeps the pane and stays
/// live, though the pane also verifies for the starting CLI. The holder's context names the pane
/// too, so no sibling expiry may reach it. The start is not blocked and its rules run.
#[test]
#[cfg(unix)]
fn a_startup_over_its_own_expired_row_leaves_a_live_holders_pane() -> Result<()> {
    let hub = start_hub()?;
    let pane = Pane::launch()?;
    let holder = Cli::own()?;
    stored_on(
        &hub,
        holder,
        OTHER,
        "another-thread",
        "active",
        &on_pane(holder),
    )?;
    pane_terminal(&hub, &pane, Some(OTHER))?;
    stored_on(
        &hub,
        pane.cli,
        CANONICAL,
        EXTERNAL,
        "expired",
        &on_pane(pane.cli),
    )?;
    let reported = json!({"terminal_context": on_pane(pane.cli)});
    let (outcome, bound) = ruled(&hub, &start(&hub, pane.cli, "startup", reported))?;
    assert_ruled(&outcome, bound.as_deref());
    let terminal = row(&hub, "terminals", "id", SIBLING)?.context("the terminal exists")?;
    assert_eq!(terminal["session_id"], OTHER, "the holder keeps the pane");
    assert_eq!(session(&hub, OTHER)?["status"], "active");
    Ok(())
}

/// A startup from the CLI on its own pane over its expired row, whose stored terminal context is
/// `stored`; the pane `SIBLING` runs another pane's shell, so its terminal proof is refused. The
/// pane is bound to `holder`. Returns the hub, after the start, and the outcome.
#[cfg(unix)]
fn refused_pane_start(stored: Option<Cli>, holder: &str) -> Result<(Hub, AdapterOutcome)> {
    let hub = start_hub()?;
    let own = Pane::launch()?;
    let elsewhere = Pane::launch()?;
    if holder == OTHER {
        let other = Cli::own()?;
        stored_on(
            &hub,
            other,
            OTHER,
            "another-thread",
            "active",
            &other.context(),
        )?;
    }
    let stored = on_pane(stored.unwrap_or(own.cli));
    stored_on(&hub, own.cli, CANONICAL, EXTERNAL, "expired", &stored)?;
    pane_terminal(&hub, &elsewhere, Some(holder))?;
    let reported = json!({"terminal_context": on_pane(own.cli)});
    let (outcome, bound) = ruled(&hub, &start(&hub, own.cli, "startup", reported))?;
    assert_ruled(&outcome, bound.as_deref());
    assert_eq!(session(&hub, CANONICAL)?["status"], "expired");
    Ok((hub, outcome))
}

/// R1 (RED 5376, FAIL at RED on the Block). A startup over its own expired row, whose stored pid
/// and birth are its CLI's and whose pane is still bound to it, releases that pane when the
/// terminal proof is refused, and the row forgets the pane. The row stays expired.
#[test]
#[cfg(unix)]
fn a_refused_pane_bound_to_the_expired_row_is_released() -> Result<()> {
    let (hub, _) = refused_pane_start(None, CANONICAL)?;
    let terminal = row(&hub, "terminals", "id", SIBLING)?.context("the terminal exists")?;
    assert_eq!(terminal["session_id"], Value::Null, "the pane is released");
    let context = &session(&hub, CANONICAL)?["terminal_context"];
    assert_eq!(context.get("gobby_terminal_id"), None, "{context}");
    Ok(())
}

/// R1b (RED 5376, FAIL at RED on the Block). As R1, but the refused pane is bound to another
/// live session: that binding is unchanged.
#[test]
#[cfg(unix)]
fn a_refused_pane_bound_to_another_session_is_kept() -> Result<()> {
    let (hub, _) = refused_pane_start(None, OTHER)?;
    let terminal = row(&hub, "terminals", "id", SIBLING)?.context("the terminal exists")?;
    assert_eq!(
        terminal["session_id"], OTHER,
        "the other session keeps the pane"
    );
    Ok(())
}

/// R1c (RED 5376, FAIL at RED on the Block). As R1, but the row stores another, ended CLI's pid
/// and birth: the pane binding and the stored terminal id are unchanged, because this start's CLI
/// is not the one the row last stored.
#[test]
#[cfg(unix)]
fn a_refused_pane_of_another_cli_process_is_kept() -> Result<()> {
    let (hub, _) = refused_pane_start(Some(Cli::ended()?), CANONICAL)?;
    let terminal = row(&hub, "terminals", "id", SIBLING)?.context("the terminal exists")?;
    assert_eq!(
        terminal["session_id"], CANONICAL,
        "the binding is unchanged"
    );
    let context = &session(&hub, CANONICAL)?["terminal_context"];
    assert_eq!(context["gobby_terminal_id"], SIBLING, "{context}");
    Ok(())
}

/// The pid this rows' worker child hooks from; no process has it.
#[cfg(unix)]
const WORKER_HOOK_PID: u32 = 918_273_645;

/// A3 (RED 5376, PASS guard). A Codex shared worker's start over the active row registered to
/// that worker, whose payload lies about a live CLI's pid and birth and names a pane: the rule
/// pass sees no owner process, the pane is not bound, and the stored row holds neither the
/// payload's nor the worker's pid or birth. A worker has no CLI proof, so it gets no verified
/// owner and no verified session (start_authority.rs `prove_local_cli`); the door shows neither
/// directly, so this row asserts their effects. The worker is a pane's shell, so the pane would
/// verify for it if a worker could bind.
#[test]
#[cfg(unix)]
fn a_shared_workers_start_proves_no_owner_and_binds_no_pane() -> Result<()> {
    let hub = start_hub()?;
    let pane = Pane::launch()?;
    let born = pane.cli.born.floor() as i64;
    let start_time = ProcessStart::from_unix_micros(born * 1_000_000);
    let claimant = PeerClaimant::SharedHost {
        parent_pid: pane.cli.pid,
        start: start_time,
    };
    let worker = VerifiedSocketPeer::new(WORKER_HOOK_PID, start_time, Some(claimant));
    pane_terminal(&hub, &pane, None)?;
    sql(
        &hub,
        &format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                session_type, terminal_context)
             VALUES ('{CANONICAL}', '{EXTERNAL}', '{HUB}', 'codex', '{PROJECT}', 'active',
                'terminal', '{{}}');
             INSERT INTO codex_thread_hosts (machine_id, external_id, host_pid, host_create_time)
             VALUES ('{HUB}', '{EXTERNAL}', {}, {born})",
            pane.cli.pid
        ),
    )?;
    let liar = Cli::own()?;
    let reported = json!({"terminal_context": on_pane(liar)});
    let mut delivery = start(&hub, liar, "startup", reported)
        .source("codex")
        .peer(Some(worker));
    delivery.hook_type = "SessionStart";
    let seen = Arc::new(OwnerSeen::default());
    let parts = Parts {
        codex: Some(session_codex_observations(Some(hub.home.as_path()))),
        ..Parts::with(&seen)
    };
    let outcome = run(&binding(&hub, parts), &delivery)?
        .map_err(|error| anyhow::anyhow!("the door refused: {error:?}"))?;
    let owners = seen.owners()?;
    assert_eq!(owners.len(), 1, "one rule pass ran: {:?}", outcome.response);
    let [pid, birth, _] = &owners[0];
    assert_eq!((pid, birth), (&None, &None), "{:?}", outcome.response);
    let terminal = row(&hub, "terminals", "id", SIBLING)?.context("the terminal exists")?;
    assert_eq!(terminal["session_id"], Value::Null, "no pane is bound");
    let context = &session(&hub, CANONICAL)?["terminal_context"];
    assert_eq!(context.get("parent_pid"), None, "{context}");
    assert_eq!(context.get("parent_create_time"), None, "{context}");
    Ok(())
}

/// R9 (S6): the rebind of a resume waits for the thread's registration lock.
#[test]
fn a_resume_waits_for_the_threads_registration_lock() -> Result<()> {
    let hub = start_hub()?;
    Cli::ended()?.stores(&hub, "claude", CANONICAL, EXTERNAL, "expired")?;
    let delivery = start(&hub, Cli::own()?, "resume", json!({}));
    let pool = own_pool(&hub)?;
    let (held, acquired) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || -> Result<bool> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(pool.transaction(None, async |tx| -> Result<bool> {
            tx.acquire_lock(&SessionLock::Registration {
                external_id: EXTERNAL,
                source: "claude",
                session_type: "terminal",
            })
            .await?;
            held.send(())?;
            // pg_locks is read live on every statement, so each round trip paces the loop.
            // The deadline is a failsafe only.
            let failsafe = Instant::now() + Duration::from_secs(20);
            while Instant::now() < failsafe {
                let waiting: i64 = tx
                    .query_one(
                        "SELECT count(*) FROM pg_locks
                         WHERE locktype = 'advisory' AND NOT granted
                           AND pid <> pg_backend_pid()
                           AND database = (SELECT oid FROM pg_database
                                           WHERE datname = current_database())",
                        &[],
                    )
                    .await?
                    .try_get(0)?;
                if waiting > 0 {
                    return Ok(true);
                }
            }
            Ok(false)
        }))
    });
    acquired.recv()?;
    answer(&hub, &delivery)?;
    let waited = holder.join().expect("the lock holder ends")?;
    assert!(waited, "the resume did not wait on the registration lock");
    assert_eq!(session(&hub, CANONICAL)?["status"], "active");
    Ok(())
}

/// R9 (S6): a resume moves the ended CLI's row onto the resuming one.
#[test]
fn a_resume_rebinds_the_row_to_the_new_cli() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    Cli::ended()?.stores(&hub, "claude", CANONICAL, EXTERNAL, "expired")?;
    answer(&hub, &start(&hub, cli, "resume", json!({})))?;
    let resumed = session(&hub, CANONICAL)?;
    assert_eq!(resumed["status"], "active");
    assert_eq!(resumed["terminal_context"]["parent_pid"], cli.pid);
    Ok(())
}

/// R10 (S8, security C3): a child start expires the parent it names, but only in the admitted
/// machine and project; a parent on another machine or in another project stays live.
/// `fork` is neither a fresh start, which drops an inherited parent, nor a compact one.
#[test]
fn a_child_start_expires_its_parent_in_scope() -> Result<()> {
    let elsewhere = [
        None,
        Some(format!("machine_id = '{NODE}'")),
        Some(format!("project_id = '{NODE_PROJECT}'")),
    ];
    for foreign in elsewhere {
        let expected = if foreign.is_some() {
            "active"
        } else {
            "expired"
        };
        let hub = start_hub()?;
        Cli::ended()?.stores(&hub, "claude", CANONICAL, "parent", "active")?;
        if let Some(column) = &foreign {
            sql(
                &hub,
                &format!("UPDATE sessions SET {column} WHERE id = '{CANONICAL}'"),
            )?;
        }
        let parent = json!({"parent_session_id": CANONICAL});
        answer(&hub, &start(&hub, Cli::own()?, "fork", parent))?;
        assert!(thread(&hub, EXTERNAL)?.is_some(), "the child is registered");
        assert_eq!(session(&hub, CANONICAL)?["status"], expected);
    }
    Ok(())
}

/// R10 (S8): a session that names itself as its parent stays live, and a compact start leaves the
/// parent it names alone.
#[test]
fn a_start_spares_itself_and_a_compacted_rows_parent() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
    let itself = json!({"parent_session_id": CANONICAL});
    answer(&hub, &start(&hub, cli, "fork", itself))?;
    assert_eq!(session(&hub, CANONICAL)?["status"], "active");

    let hub = start_hub()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "expired")?;
    hub.variables(CANONICAL, &json!({"handoff_source": "compact"}))?;
    Cli::ended()?.stores(&hub, "claude", SIBLING, "parent", "active")?;
    transcribed(&hub)?;
    let parent = json!({"parent_session_id": SIBLING});
    assert_compact_activated(&hub, &compact(&hub, cli, parent)?)?;
    assert_eq!(session(&hub, CANONICAL)?["status"], "active");
    assert_eq!(session(&hub, SIBLING)?["status"], "active");
    Ok(())
}

/// R11 (S12): a spawned run's start records the provider's own session id on the run.
#[test]
fn a_spawned_runs_start_records_its_provider_session() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
    spawned(&hub, CANONICAL, "claude")?;
    answer(&hub, &start(&hub, cli, "startup", json!({})))?;
    let run = row(&hub, "agent_runs", "id", RUN)?.context("the run exists")?;
    let metadata = &run["resume_metadata_json"];
    assert_eq!(metadata["provider_native_session_id"], EXTERNAL);
    Ok(())
}

/// The session processor's host over the one transcript a row registers.
struct OneTranscript {
    root: PathBuf,
    path: PathBuf,
    hub: Uuid,
}

impl ProcessorHost for OneTranscript {
    fn ledger(&self) -> Option<LiveLedger<'_>> {
        None
    }

    fn wall_clock(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn reads_quota(&self, _provider: &str, _signal: &QuotaSignal) -> bool {
        false
    }

    fn turn_generation(&self, _id: Uuid) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async { Ok(0) })
    }

    fn observe_quota<'a>(
        &'a self,
        _provider: &'a str,
        _source_key: String,
        _signals: Vec<QuotaSignal>,
    ) -> BoxFut<'a, Result<(), DomainError>> {
        Box::pin(async { Ok(()) })
    }

    fn local_machine(&self) -> Uuid {
        self.hub
    }

    fn transcript_roots(&self) -> Vec<PathBuf> {
        vec![self.root.clone()]
    }

    fn session(&self, _id: Uuid) -> BoxFut<'_, Result<Option<ProcessorSession>, DomainError>> {
        Box::pin(async {
            Ok(Some(ProcessorSession {
                machine_id: self.hub,
                source: "claude".to_owned(),
                transcript_path: Some(self.path.clone()),
            }))
        })
    }

    fn observe(&self, _event: ProcessorEvent) -> BoxFut<'_, Result<(), DomainError>> {
        Box::pin(async { Ok(()) })
    }

    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn sleep(&self, delay: Duration) -> BoxFut<'_, ()> {
        Box::pin(tokio::time::sleep(delay))
    }
}

/// The other lanes' parts a start needs: a processor to watch and a claim commit that succeeds.
struct Ports {
    processor: Option<Arc<Processor>>,
}

impl LaneOverrides for Ports {
    fn processor(&self) -> Option<Arc<Processor>> {
        self.processor.clone()
    }

    fn startup_claim_commit(&self) -> Option<Arc<dyn StartupClaimCommit>> {
        Some(Arc::new(Committed))
    }
}

struct Committed;

impl StartupClaimCommit for Committed {
    fn commit<'a>(
        &'a self,
        _session: &'a SessionRow,
        _metadata: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { Ok(()) })
    }
}

/// R13 (SM10, SM13): a start claims the startup context once and registers its transcript.
#[test]
fn a_start_claims_its_context_and_registers_its_transcript() -> Result<()> {
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
    let transcript = claude_transcript(&hub)?;
    let host = OneTranscript {
        root: hub.home.clone(),
        path: transcript.clone(),
        hub: Uuid::parse_str(HUB)?,
    };
    let processor = Arc::new(Processor::new(Arc::new(host), hub.home.join("cache")));
    let ports = Ports {
        processor: Some(Arc::clone(&processor)),
    };
    let delivery = start(&hub, cli, "startup", json!({"transcript_path": transcript}));
    answer_with(&hub, &delivery, Some(Arc::new(ports)))?;
    assert_eq!(session(&hub, CANONICAL)?["startup_claim_generation"], 1);
    let registered = processor
        .state(Uuid::parse_str(CANONICAL)?)
        .context("the session is registered")?;
    assert_eq!(registered.transcript_path, transcript);
    Ok(())
}

/// The mark a finished activation leaves.
const ACTIVATED: &str = "_session_activation_completed";

/// Configures no default agent. The fixture hub has neither a `default_agent` setting nor an
/// enabled definition of the default agent. So a session that stores no agent would hold its
/// activation (gagents session_start_activation.rs: `Held("definition_unavailable")`). The
/// reconcile would then write only its baseline, with no [`ACTIVATED`] mark
/// (hook_activation_reconcile.rs `Repair::Baseline`). With `"none"`, the owner answers unbound
/// and the reconcile finishes. Only the rows that read [`ACTIVATED`] off such a session call
/// this.
fn no_default_agent(hub: &Hub) -> Result<()> {
    sql(
        hub,
        r#"INSERT INTO config_store (key, value) VALUES ('default_agent', '"none"')"#,
    )
}

/// A Claude hook of the session `CANONICAL`, whose payload names `machine`. A local one comes
/// as [`start`]'s does: the hub's key, an admitted envelope and the live CLI the kernel proved.
/// A node's keeps the node's own key (`Delivery::claude`).
fn hook(
    hub: &Hub,
    scope: EpochScope,
    machine: &str,
    kind: &'static str,
    event: &str,
) -> Result<Delivery> {
    let cwd = match scope {
        EpochScope::Local => hub.project_dir.as_str(),
        EpochScope::Remote(_) => "/srv/node-app",
    };
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": cwd,
        "machine_id": machine,
        "hook_event_name": event,
        "prompt": "Summarise the open tasks in this project.",
        "tool_name": "Read",
        "tool_input": {"file_path": "README.md"},
    });
    let delivery = Delivery::claude(kind, scope, input).header(CANONICAL);
    Ok(match scope {
        EpochScope::Local => delivery
            .peer(Some(Cli::own()?.peer()))
            .hub_key()
            .envelope(ENVELOPE),
        EpochScope::Remote(_) => delivery,
    })
}

/// R16 (9664): a start repairs the missing agent identity and its step state, then marks both.
#[test]
fn a_start_activates_the_stored_agent_and_its_steps() -> Result<()> {
    const STEPPER: &str = "fixture-start-stepper";
    const DEFINITION: &str = "26898000-0000-4000-8000-0000000000d1";
    let hub = start_hub()?;
    let cli = Cli::own()?;
    cli.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
    hub.variables(CANONICAL, &json!({"_agent_type": STEPPER}))?;
    sql(
        &hub,
        &format!(
            r#"INSERT INTO agent_definitions (id, name, project_id, enabled, definition_json, source)
               VALUES ('{DEFINITION}', '{STEPPER}', NULL, true,
                 '{{"prompts": {{"agent": "Synthetic agent."}}, "workflows": {{"rule_selectors": {{}}}}}}',
                 'custom');
               INSERT INTO agent_step_workflows
                 (id, agent_definition_id, steps_json, variables_json, exit_condition)
               VALUES (gen_random_uuid(), '{DEFINITION}',
                 '[{{"name": "fixture-begin"}}, {{"name": "fixture-finish"}}]', '{{}}', NULL)"#
        ),
    )?;
    activated(&hub, &start(&hub, cli, "startup", json!({})))?;
    let stored = variables(&hub, CANONICAL)?;
    assert_eq!(stored["_agent_type"], STEPPER);
    assert_eq!(stored["step_workflow_complete"], false);
    assert_eq!(stored[ACTIVATED], true);
    let steps = row(&hub, "agent_step_instances", "session_id", CANONICAL)?
        .context("the step instance exists")?;
    assert_eq!(steps["agent_name"], STEPPER);
    Ok(())
}

/// R17 (9543): a Grok transcript is recorded from the configured folder alone.
#[test]
fn a_grok_start_records_only_a_transcript_under_its_folder() -> Result<()> {
    for inside in [true, false] {
        let hub = start_hub()?;
        // The session stores no agent: without this its activation is held, and no mark is
        // written ([`no_default_agent`]).
        no_default_agent(&hub)?;
        let cli = Cli::own()?;
        cli.stores(&hub, "grok", CANONICAL, EXTERNAL, "active")?;
        // A temporary path holds no other character that Grok escapes.
        let project = hub.project_dir.replace('/', "%2F");
        let folder = if inside {
            ".grok/sessions"
        } else {
            "elsewhere"
        };
        let transcript = written(
            hub.home
                .join(folder)
                .join(project)
                .join(EXTERNAL)
                .join("updates.jsonl"),
        )?;
        let reported = json!({"transcript_path": transcript});
        let mut delivery = start(&hub, cli, "startup", reported).source("grok");
        // Grok's own hook name: its aliases know `SessionStart`, not Claude's `session-start`.
        delivery.hook_type = "SessionStart";
        activated(&hub, &delivery)?;
        let stored = session(&hub, CANONICAL)?;
        let expected = if inside {
            json!(transcript)
        } else {
            Value::Null
        };
        assert_eq!(stored["transcript_path"], expected);
        assert_eq!(variables(&hub, CANONICAL)?[ACTIVATED], true);
    }
    Ok(())
}

/// R17 (9543, 9693): the start pass ahead of an AGY prompt records the transcript at the thread's
/// place in AGY's folder. A path it reports elsewhere, and a link out of the folder, are refused.
#[test]
fn an_agy_start_records_only_its_own_transcript() -> Result<()> {
    for (inside, linked) in [
        (true, false),
        (false, false),
        #[cfg(unix)]
        (true, true),
    ] {
        let hub = start_hub()?;
        // The session stores no agent: without this its activation is held, and no mark is
        // written ([`no_default_agent`]).
        no_default_agent(&hub)?;
        let cli = Cli::own()?;
        cli.stores(&hub, "agy", CANONICAL, EXTERNAL, "active")?;
        let logs = format!("{EXTERNAL}/.system_generated/logs/transcript_full.jsonl");
        let own = hub.home.join(".gemini/antigravity-cli/brain").join(logs);
        let outside = hub.home.join("elsewhere/transcript_full.jsonl");
        #[cfg(unix)]
        if linked {
            std::fs::create_dir_all(own.parent().context("a logs folder")?)?;
            std::os::unix::fs::symlink(written(outside.clone())?, &own)?;
        }
        let reported = if inside { own } else { outside };
        if !linked {
            written(reported.clone())?;
        }
        let input = json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": HUB,
            "terminal_context": cli.context(),
            "transcript_path": reported,
        });
        let delivery = Delivery::claude("PreInvocation", EpochScope::Local, input)
            .source("agy")
            .peer(Some(cli.peer()))
            .hub_key();
        activated(&hub, &delivery)?;
        let expected = if inside && !linked {
            json!(reported)
        } else {
            Value::Null
        };
        let stored = session(&hub, CANONICAL)?;
        assert_eq!(stored["transcript_path"], expected, "linked {linked}");
        assert_eq!(variables(&hub, CANONICAL)?[ACTIVATED], true);
    }
    Ok(())
}

/// R17 (9543, 9693): a Droid start records the transcript it reports, but only the thread's own
/// file in Droid's folder. One outside it, and a link that leads out of it, are refused.
#[test]
fn a_droid_start_records_only_its_own_transcript() -> Result<()> {
    for (inside, linked) in [
        (true, false),
        (false, false),
        #[cfg(unix)]
        (true, true),
    ] {
        let hub = start_hub()?;
        // The session stores no agent: without this its activation is held, and no mark is
        // written ([`no_default_agent`]).
        no_default_agent(&hub)?;
        let cli = Cli::own()?;
        cli.stores(&hub, "droid", CANONICAL, EXTERNAL, "active")?;
        let name = format!("{EXTERNAL}.jsonl");
        let own = hub.home.join(".factory/sessions/fixture").join(&name);
        let outside = hub.home.join("elsewhere").join(&name);
        #[cfg(unix)]
        if linked {
            std::fs::create_dir_all(own.parent().context("a project folder")?)?;
            std::os::unix::fs::symlink(written(outside.clone())?, &own)?;
        }
        let reported = if inside { own } else { outside };
        if !linked {
            written(reported.clone())?;
        }
        let payload = json!({"transcript_path": reported});
        let mut delivery = start(&hub, cli, "startup", payload).source("droid");
        delivery.hook_type = "SessionStart";
        activated(&hub, &delivery)?;
        let expected = if inside && !linked {
            json!(reported)
        } else {
            Value::Null
        };
        let stored = session(&hub, CANONICAL)?;
        assert_eq!(stored["transcript_path"], expected, "linked {linked}");
        assert_eq!(variables(&hub, CANONICAL)?[ACTIVATED], true);
    }
    Ok(())
}

/// R18 (9683): a prompt and a tool call reconcile too, and no later event does.
#[test]
fn only_prompts_and_tool_calls_reconcile_after_the_start() -> Result<()> {
    for (kind, event, expected) in [
        ("user-prompt-submit", "UserPromptSubmit", json!(true)),
        ("pre-tool-use", "PreToolUse", json!(true)),
        ("post-tool-use", "PostToolUse", Value::Null),
    ] {
        let hub = start_hub()?;
        // The session stores no agent: without this its activation is held, and no mark is
        // written ([`no_default_agent`]).
        no_default_agent(&hub)?;
        Cli::own()?.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
        activated(&hub, &hook(&hub, EpochScope::Local, HUB, kind, event)?)?;
        let stored = variables(&hub, CANONICAL)?;
        assert_eq!(stored[ACTIVATED], expected, "{event}");
    }
    Ok(())
}

/// R18 (9683): a local delivery that only names a node does not reconcile the node's session.
/// A node's own hook that names a conversation is refused before any reconcile: the hub cannot
/// prove the CLI behind it (GREEN session_claim.rs:158; Python `session_claim.py` `claim_hook`,
/// a 403 `claimant_unverified`).
#[test]
fn a_payload_machine_does_not_select_the_reconciled_scope() -> Result<()> {
    for (label, scope) in [("node", node()?), ("local", EpochScope::Local)] {
        let hub = start_hub()?;
        // The session stores no agent: without this its activation is held, and no mark is
        // written whatever the scope ([`no_default_agent`]).
        no_default_agent(&hub)?;
        hub.session(CANONICAL, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
        let delivery = hook(&hub, scope, NODE, "pre-tool-use", "PreToolUse")?;
        let pass = Recorder::new(allow);
        let outcome = run(&binding(&hub, activating(&pass)), &delivery)?;
        if !matches!(scope, EpochScope::Local) {
            assert_eq!(outcome, unverified(), "a node's hook");
        }
        let stored = variables(&hub, CANONICAL)?;
        assert_eq!(stored[ACTIVATED], Value::Null, "{label}");
        assert_eq!(stored["_agent_workspace_dir"], Value::Null, "{label}");
    }
    Ok(())
}

/// R20 (9614): a reconcile stuck on a lock spends its own share of the budget, the hook still
/// answers, and the next hook finishes the work.
#[test]
fn a_stalled_reconcile_does_not_stall_the_hook() -> Result<()> {
    const BUDGET: Duration = Duration::from_secs(8);
    let hub = start_hub()?;
    no_default_agent(&hub)?;
    Cli::own()?.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
    let call = || hook(&hub, EpochScope::Local, HUB, "pre-tool-use", "PreToolUse");
    let pass = Recorder::new(allow);
    let door = binding(&hub, activating(&pass));
    let lock = StepInstanceMutation::new(Uuid::parse_str(CANONICAL)?);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // The lock holder is another process's connection, so it takes none of the door's pool.
    let holder = own_pool(&hub)?;
    let (elapsed, answered) =
        runtime.block_on(holder.transaction(Some(&lock), async |_txn| -> Result<_> {
            let begun = Instant::now();
            let delivery = call()?.deadline(begun + BUDGET);
            let outcome = door.execute(delivery.admitted()).await;
            Ok((begun.elapsed(), outcome.is_ok()))
        }))?;
    assert!(answered, "the hook answers while the reconcile is stuck");
    assert!(elapsed < BUDGET, "the hook took {elapsed:?}");
    assert!(pass.seen().is_some(), "the rule pass still ran");
    assert_eq!(variables(&hub, CANONICAL)?[ACTIVATED], Value::Null);
    // The next hook goes through the same door on the runtime its pool's connections belong to.
    let outcome = runtime.block_on(door.execute(call()?.admitted()));
    outcome.map_err(|error| anyhow::anyhow!("the door refused: {error:?}"))?;
    assert_eq!(variables(&hub, CANONICAL)?[ACTIVATED], true);
    Ok(())
}

/// S23: the rule pass after a start that creates a session is bound to that new session.
#[test]
fn a_new_session_binds_the_rule_pass_that_follows() -> Result<()> {
    let hub = start_hub()?;
    let delivery = start(&hub, Cli::own()?, "clear", json!({}));
    let pass = Recorder::new(allow);
    run(&binding(&hub, Parts::with(&pass)), &delivery)?
        .map_err(|error| anyhow::anyhow!("the door refused: {error:?}"))?;
    let created = thread(&hub, EXTERNAL)?.context("the session is registered")?;
    let bound = pass.seen().and_then(|seen| seen.session_id);
    let bound = bound.context("the rule pass is bound to a session")?;
    assert_eq!(created["id"], json!(bound));
    Ok(())
}

/// R21 (S13): the first work prompt after a deferred start runs that start and drops the
/// context queued before it.
#[test]
fn a_work_prompt_runs_the_deferred_start() -> Result<()> {
    let hub = start_hub()?;
    Cli::own()?.stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
    let queued = json!([{"id": "queued-1", "text": "stale"}]);
    hub.variables(
        CANONICAL,
        &json!({
            "_help_deferred_activation": true,
            "grok_pending_briefing": queued,
            "grok_pending_turn_context": queued,
            "grok_pending_delivery": {"envelope_id": "stale-1", "components": queued},
        }),
    )?;
    let kind = "user-prompt-submit";
    let delivery = hook(&hub, EpochScope::Local, HUB, kind, "UserPromptSubmit")?;
    let ports = Ports { processor: None };
    answer_with(&hub, &delivery, Some(Arc::new(ports)))?;
    let stored = variables(&hub, CANONICAL)?;
    assert_eq!(stored["_help_deferred_activation"], false);
    assert_eq!(stored["grok_pending_briefing"], json!([]));
    assert_eq!(stored["grok_pending_turn_context"], json!([]));
    assert_eq!(stored["grok_pending_delivery"], Value::Null);
    Ok(())
}

/// A live process named `codex`, waiting in the project like a seat TUI.
pub(crate) struct Seat {
    child: Child,
    pub(crate) cli: Cli,
    _dir: LaunchDir,
}

impl Seat {
    pub(crate) fn launch(hub: &Hub) -> Result<Self> {
        let dir = launch_dir()?;
        let codex = dir.path().join("codex");
        link_signed_bash(&codex)?;
        let child = Command::new(&codex)
            .args(["-c", "read -r line"])
            .current_dir(&hub.project_dir)
            .stdin(Stdio::piped())
            .spawn()?;
        let cli = Cli::of(child.id())?;
        Ok(Self {
            child,
            cli,
            _dir: dir,
        })
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        // The shell ends when its input closes.
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

/// A thread id minted now, and the rollout a terminal TUI writes for it.
pub(crate) fn cleared_thread(hub: &Hub) -> Result<(String, PathBuf)> {
    let minted = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let id = Uuid::from_u128((minted << 80) | (0x7 << 76) | (0x2 << 62) | 0x26898).to_string();
    let folder = hub.home.join(".codex/sessions/2026/12/19");
    std::fs::create_dir_all(&folder)?;
    let rollout = folder.join(format!("rollout-2026-12-19T00-00-00-{id}.jsonl"));
    let payload = json!({"id": id, "originator": "codex-tui"});
    let header = json!({"type": "session_meta", "payload": payload});
    std::fs::write(&rollout, format!("{header}\n"))?;
    Ok((id, rollout))
}

/// The Codex `/clear` start `cli` sends for `thread`, reporting `reported` as its process.
fn clear(hub: &Hub, cli: Cli, thread: &str, rollout: &Path, reported: Cli) -> Delivery {
    let payload = json!({
        "session_id": thread,
        "transcript_path": rollout,
        "terminal_context": reported.context(),
    });
    let mut delivery = start(hub, cli, "clear", payload).source("codex");
    // Codex's own hook name: its table knows only `SessionStart`, not Claude's `session-start`.
    delivery.hook_type = "SessionStart";
    delivery
}

/// R12 (SM1-SM5): a proven seat's clear retires the session it hosted and starts fresh.
#[test]
fn a_proven_seats_clear_retires_its_predecessor() -> Result<()> {
    let hub = start_hub()?;
    let seat = Seat::launch(&hub)?;
    seat.cli
        .stores(&hub, "codex", CANONICAL, "cleared", "active")?;
    hub.variables(
        CANONICAL,
        &json!({"_carried_context_systemMessage": [["fixture", "waiting context"]]}),
    )?;
    let (id, rollout) = cleared_thread(&hub)?;
    answer(&hub, &clear(&hub, seat.cli, &id, &rollout, seat.cli))?;
    assert_eq!(session(&hub, CANONICAL)?["status"], "expired");
    let successor = thread(&hub, &id)?.context("the successor is registered")?;
    let facts = variables(&hub, successor["id"].as_str().context("a session id")?)?;
    assert_eq!(facts["_agent_type"], "default");
    assert_eq!(facts["_clear_identity_reset"], true);
    assert_eq!(facts["parent_turn_seq"], 0);
    assert_eq!(facts["_carried_context_systemMessage"], Value::Null);
    // The clear bind's own mark: gsessions clear_lineage.rs:53-56 and :144-147 are the only
    // writers of this key in crates/ (Python `_terminal_lineage.py`). The successor's parent
    // stays null whether the bind runs or not, so the parent link witnesses nothing.
    assert_eq!(variables(&hub, CANONICAL)?[FRESH_SESSION_RETIRED], true);
    Ok(())
}

/// Written by the clear bind on the predecessor it retires, and by nothing else.
const FRESH_SESSION_RETIRED: &str = "fresh_session_retired";

/// Two seats in one directory: either could have run the clear, so no clear binds a
/// predecessor. The clearing CLI's own session still expires, by context reuse: the new
/// session shares its terminal context (GREEN materialize/native.rs:366 `expire_terminal`;
/// Python `materialize.py:272`, `terminal_runtime.py:136`, `handoff_identity.py:70`).
#[test]
fn an_ambiguous_seats_clear_retires_nothing() -> Result<()> {
    let hub = start_hub()?;
    let (seat, other) = (Seat::launch(&hub)?, Seat::launch(&hub)?);
    seat.cli
        .stores(&hub, "codex", CANONICAL, "cleared", "active")?;
    other
        .cli
        .stores(&hub, "codex", SIBLING, "neighbour", "active")?;
    let (id, rollout) = cleared_thread(&hub)?;
    let before = session(&hub, SIBLING)?;
    answer(&hub, &clear(&hub, seat.cli, &id, &rollout, seat.cli))?;
    thread(&hub, &id)?.context("the new thread is tracked")?;
    // Security C1: an ambiguous seat binds nothing, so the clear retires no session.
    assert_eq!(session(&hub, SIBLING)?, before);
    assert_eq!(session(&hub, CANONICAL)?["status"], "expired");
    let stored = variables(&hub, CANONICAL)?;
    assert_eq!(
        stored["contested_terminal_expiry"]["cause"],
        "context_reuse"
    );
    assert_eq!(stored.get(FRESH_SESSION_RETIRED), None, "no clear bind ran");
    Ok(())
}

/// Security C1: a payload that names another session's process binds nothing to it. The proven
/// seat's session retires; the named session stays as it was, and the successor takes no
/// parent link to it.
#[test]
fn a_clear_ignores_the_process_its_payload_names() -> Result<()> {
    let hub = start_hub()?;
    let (seat, stranger) = (Seat::launch(&hub)?, Cli::own()?);
    seat.cli
        .stores(&hub, "codex", CANONICAL, "cleared", "active")?;
    stranger.stores(&hub, "codex", SIBLING, "stranger", "active")?;
    let before = session(&hub, SIBLING)?;
    let (id, rollout) = cleared_thread(&hub)?;
    answer(&hub, &clear(&hub, seat.cli, &id, &rollout, stranger))?;
    assert_eq!(
        session(&hub, SIBLING)?,
        before,
        "the named session is untouched"
    );
    let successor = thread(&hub, &id)?.context("the successor is registered")?;
    assert_ne!(successor["parent_session_id"], json!(SIBLING));
    assert_eq!(session(&hub, CANONICAL)?["status"], "expired");
    Ok(())
}

/// R3 (S19): a spawned run's clear ends the run, so the new thread is not tracked.
#[test]
fn a_spawned_runs_clear_is_refused() -> Result<()> {
    let hub = start_hub()?;
    let seat = Seat::launch(&hub)?;
    seat.cli
        .stores(&hub, "codex", CANONICAL, "cleared", "active")?;
    spawned(&hub, CANONICAL, "codex")?;
    let (id, rollout) = cleared_thread(&hub)?;
    let answer = answer(&hub, &clear(&hub, seat.cli, &id, &rollout, seat.cli))?;
    // Codex renders a start block whole (codex_impl/hooks_adapter.py:647-652; gingress
    // adapters/codex.rs:315-326).
    let answer: Value = serde_json::from_str(&answer)?;
    assert_eq!(
        answer,
        json!({
            "continue": false,
            "decision": "block",
            "reason": "Clear ends this spawned agent run.",
        })
    );
    assert_eq!(thread(&hub, &id)?, None, "the refused clear is not tracked");
    Ok(())
}

#[cfg(unix)]
const WORKSPACE: &str = "26898000-0000-4000-8000-0000000000b1";
#[cfg(unix)]
const TAB: &str = "26898000-0000-4000-8000-0000000000b2";
#[cfg(unix)]
const LABELED_PANE: &str = "26898000-0000-4000-8000-0000000000b3";

/// The hub's pane rows behind a workspace reader whose published events the test reads.
#[cfg(unix)]
struct LabelPorts {
    store: WorkspaceReadStore,
    published: mpsc::UnboundedSender<Value>,
}

#[cfg(unix)]
impl WorkspaceReadPorts for LabelPorts {
    fn publish(&self, _: &str, _: WorkspaceEventScope<'_>, event: Value) {
        let _ = self.published.send(event);
    }

    fn read(
        &self,
        _: WorkspaceReadSelection,
        _: bool,
    ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>> {
        panic!("a label announcement reads no snapshot")
    }

    fn pane(&self, pane: Uuid) -> BoxFut<'_, Result<Option<(String, Value)>, WorkspaceOpError>> {
        Box::pin(self.store.pane(pane))
    }
}

/// Label (carried from #27005 5300/5301): a start that rebinds its terminal away from the
/// stale session that last held it clears the pane label and announces `pane.renamed` through
/// the door's workspace reader once, after the bind commits (`storage/terminals.py:517-518`,
/// `runner_broadcasting.py:148-163`).
#[test]
#[cfg(unix)]
fn a_start_rebind_from_a_stale_holder_announces_the_cleared_label_once() -> Result<()> {
    let hub = start_hub()?;
    let pane = Pane::launch()?;
    let process = json!({"pgid": pane.child.id(), "start_time": pane.started});
    Cli::ended()?.stores(&hub, "claude", OTHER, "another-thread", "expired")?;
    pane.cli
        .stores(&hub, "claude", CANONICAL, EXTERNAL, "active")?;
    sql(
        &hub,
        &format!(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
                project_id, locator, locator_key, host_epoch, process, last_bound_session_id)
             VALUES ('{SIBLING}', 'native', 'gobby', 'live', 'fixture', '{HUB}', '{PROJECT}',
                '{{\"pane\": \"fixture\"}}', 'fixture', 'fixture', '{process}', '{OTHER}');
             INSERT INTO workspaces (id, machine_id, ref, name)
                VALUES ('{WORKSPACE}', '{HUB}', 0, 'pane-labels');
             INSERT INTO workspace_tabs (id, workspace_id, ref, project_id, position, layout)
                VALUES ('{TAB}', '{WORKSPACE}', 0, '{PROJECT}', 0,
                    '{{\"kind\": \"pane\", \"pane_id\": \"{LABELED_PANE}\"}}'::jsonb);
             INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label)
                VALUES ('{LABELED_PANE}', '{TAB}', 0, '{SIBLING}', true, 'stale holder')"
        ),
    )?;
    let (published, mut events) = mpsc::unbounded_channel();
    let ports = LabelPorts {
        store: WorkspaceReadStore::new(Arc::clone(&hub.pool), Uuid::parse_str(HUB)?),
        published,
    };
    let pass = Recorder::new(allow);
    let door = binding(
        &hub,
        Parts {
            workspaces: Some(WorkspaceRead::new(Arc::new(ports))),
            ..Parts::with(&pass)
        },
    );
    let mut reported = pane.cli.context();
    reported["gobby_terminal_id"] = json!(SIBLING);
    let delivery = start(
        &hub,
        pane.cli,
        "startup",
        json!({"terminal_context": reported}),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // The announcement runs detached after the commit, so it is awaited on the door's runtime.
    let (outcome, announced, again) = runtime.block_on(async {
        let outcome = door.execute(delivery.admitted()).await;
        let announced = timeout(Duration::from_secs(5), events.recv()).await;
        let again = timeout(Duration::from_millis(500), events.recv()).await;
        (outcome, announced, again)
    });
    outcome.map_err(|error| anyhow::anyhow!("the door refused: {error:?}"))?;
    let Ok(Some(event)) = announced else {
        panic!("the rebind announces the label it cleared");
    };
    assert_eq!(event["kind"], "pane.renamed");
    let panes = event["panes"]
        .as_array()
        .context("the event carries its panes")?;
    assert_eq!(panes.len(), 1, "{event}");
    assert_eq!(panes[0]["id"], LABELED_PANE);
    assert_eq!(
        panes[0]["label"],
        Value::Null,
        "the committed row has no label"
    );
    assert!(
        !matches!(again, Ok(Some(_))),
        "the cleared label is announced once"
    );
    let terminal = row(&hub, "terminals", "id", SIBLING)?.context("the terminal exists")?;
    assert_eq!(terminal["session_id"], CANONICAL);
    assert_eq!(terminal["last_bound_session_id"], CANONICAL);
    Ok(())
}
