//! RED 5151 door rows for the Codex shared worker (session_claimant.py:330-343, :411-516).
//!
//! A shared app-server worker's child sends the hooks of each thread the worker runs. The door
//! registers a thread to that worker on its start and refuses the child only where Python does.
//! The worker is the kernel-verified peer's parent, never anything the payload names.

use std::collections::HashSet;
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_core::admission::{PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::capability_signing_key::ensure_capability_signing_key;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::process_identity::process_birth_identity;
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterOutcome};
use gobby_test_support::signed_bash::{LaunchDir, launch_dir, link_signed_bash};
use serde_json::{Value, json};

use super::super::proven_pane::{Cli, Shell, live_pane};
use super::super::{
    Built, Delivery, EXTERNAL, HUB, Hub, NODE, PROJECT, Parts, Recorder, RuleDriver, SESSION,
    allow, binding, codex_port, node, run,
};
use super::{CLI_START, OTHER_PID, OWNER_PID, Owner, OwnerSeen};

/// A hook process whose parent is the shared worker `pid`, started at `start` seconds.
fn worker(pid: u32, start: i64) -> VerifiedSocketPeer {
    let start = ProcessStart::from_unix_micros(start * 1_000_000);
    let claimant = PeerClaimant::SharedHost {
        parent_pid: pid,
        start,
    };
    VerifiedSocketPeer::new(super::HOOK_PID, start, Some(claimant))
}

/// This test process: a live pid and its start, in whole seconds.
fn live_process() -> Result<(u32, i64)> {
    let pid = std::process::id();
    let identity = process_birth_identity(pid).context("this process has a birth identity")?;
    Ok((pid, identity.created_at.floor() as i64))
}

/// A hub with a Codex row for the thread, of `session_type` and `status`.
fn thread_hub(session_type: &str, status: &str) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET session_type = $1, status = $2 WHERE id = $3::text::uuid",
        &[&session_type, &status, &SESSION],
    )?;
    Ok(hub)
}

/// A hub whose thread row is not a live terminal row.
fn quiet_hub() -> Result<Hub> {
    thread_hub("terminal", "expired")
}

/// A Codex hook for the thread from `peer`, sent with the hub's API key.
fn codex_hook(hub: &Hub, hook_type: &'static str, peer: VerifiedSocketPeer) -> Delivery {
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": hook_type,
        "source": "startup",
    });
    Delivery::claude(hook_type, EpochScope::Local, input)
        .source("codex")
        .header(SESSION)
        .hub_key()
        .peer(Some(peer))
}

fn start_from(hub: &Hub, peer: VerifiedSocketPeer) -> Delivery {
    codex_hook(hub, "SessionStart", peer)
}

/// One delivery through a fresh Codex door.
fn through_door(
    hub: &Hub,
    delivery: &Delivery,
) -> Result<Result<AdapterOutcome, AdapterExecutionError>> {
    through_door_to(hub, &Recorder::new(allow), delivery)
}

/// One delivery through a fresh Codex door whose rule pass is `pass`.
fn through_door_to<D: RuleDriver + 'static>(
    hub: &Hub,
    pass: &Arc<D>,
    delivery: &Delivery,
) -> Result<Result<AdapterOutcome, AdapterExecutionError>> {
    let built: Built = Arc::default();
    let parts = Parts {
        codex: Some(codex_port(&built)),
        ..Parts::with(pass)
    };
    run(&binding(hub, parts), delivery)
}

/// The claim code that refused `outcome`, if a claim refused it.
fn claim_refusal(outcome: &Result<AdapterOutcome, AdapterExecutionError>) -> Option<&'static str> {
    let claim_codes: HashSet<&str> = ["claimant_unverified", "session_claimant_mismatch"].into();
    match outcome {
        Err(AdapterExecutionError::Forbidden { code }) if claim_codes.contains(code) => Some(code),
        _ => None,
    }
}

/// The worker the thread is registered to, as stored.
fn registered(hub: &Hub) -> Result<Option<(i32, f64)>> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_opt(
        "SELECT host_pid, host_create_time FROM codex_thread_hosts
         WHERE machine_id = $1 AND external_id = $2",
        &[&HUB, &EXTERNAL],
    )?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

/// Registers the thread to `pid` started at `start` seconds.
fn seed_host(hub: &Hub, pid: u32, start: i64) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO codex_thread_hosts (machine_id, external_id, host_pid, host_create_time)
         VALUES ($1, $2, $3, $4)",
        &[&HUB, &EXTERNAL, &i32::try_from(pid)?, &(start as f64)],
    )?;
    Ok(())
}

/// Gives the thread a startup mark that pins the CLI `pid` started at `start` seconds.
fn pin_cli(hub: &Hub, pid: u32, start: i64) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO session_startup_marks (machine_id, source, external_id, cli_pid, cli_create_time)
         VALUES ($1, 'codex', $2, $3, $4::float8)",
        &[&HUB, &EXTERNAL, &i32::try_from(pid)?, &(start as f64)],
    )?;
    Ok(())
}

fn worker_entry(pid: u32, start: i64) -> Result<Option<(i32, f64)>> {
    Ok(Some((i32::try_from(pid)?, start as f64)))
}

/// D1 (FAIL at RED: the door refuses every worker hook that names a thread). A worker's start
/// on a thread with no host and no live row registers the thread to that worker and is answered
/// (session_claimant.py:472-473, :497-516). The registered worker's start on its live row is
/// settled through the worker's registration and mints that session's token; a worker the thread
/// is not registered to gets none (session_credential.py: the hosted mint reads the registration).
#[test]
fn d1_a_workers_start_registers_its_thread() -> Result<()> {
    let hub = quiet_hub()?;
    let outcome = through_door(&hub, &start_from(&hub, worker(OWNER_PID, CLI_START)))?;
    assert_eq!(claim_refusal(&outcome), None, "the start is not refused");
    assert_eq!(registered(&hub)?, worker_entry(OWNER_PID, CLI_START)?);

    let hub = thread_hub("terminal", "active")?;
    ensure_capability_signing_key(&hub.home)?;
    seed_host(&hub, OWNER_PID, CLI_START)?;
    let outcome = through_door(&hub, &start_from(&hub, worker(OWNER_PID, CLI_START)))?;
    let credential = outcome
        .map_err(|error| anyhow::anyhow!("door refused: {error:?}"))?
        .credential
        .context("the registered worker's start mints its token")?;
    assert_eq!(credential.session_id, SESSION);
    assert_eq!(credential.provider_session_id, EXTERNAL);

    let hub = thread_hub("terminal", "active")?;
    ensure_capability_signing_key(&hub.home)?;
    let outcome = through_door(&hub, &start_from(&hub, worker(OWNER_PID, CLI_START)))?;
    let minted = outcome
        .as_ref()
        .ok()
        .and_then(|answer| answer.credential.as_ref());
    assert_eq!(minted, None, "an unregistered worker's start mints nothing");
    assert_eq!(registered(&hub)?, None, "nothing is registered");
    Ok(())
}

/// T1 (FAIL at RED). The registration names the verified peer's worker, never a pid or start time
/// the payload names.
#[test]
fn t1_the_payload_names_no_worker() -> Result<()> {
    let hub = quiet_hub()?;
    let mut start = start_from(&hub, worker(OWNER_PID, CLI_START));
    start.input["terminal_context"] = json!({
        "parent_pid": OTHER_PID,
        "parent_create_time": CLI_START + 7,
    });
    start.input["parent_pid"] = json!(OTHER_PID);
    let outcome = through_door(&hub, &start)?;
    assert_eq!(claim_refusal(&outcome), None, "the start is not refused");
    assert_eq!(registered(&hub)?, worker_entry(OWNER_PID, CLI_START)?);
    Ok(())
}

/// G1 (RED 5376, FAIL at RED on the Block: the start's own expired row is refused before the rule
/// pass). A worker's start over its thread's expired row is answered, registers the thread to the
/// verified worker, and runs one rule pass whose start names no owner process: neither the pid
/// nor the birth the payload lies about, nor the worker's (start_authority.rs drops a pid no CLI
/// proof backs). The earlier expectation, the worker's pid, came from the fixture: its worker is
/// this test process, which `is_codex_shared_host` does not recognise. This row asserts native
/// behaviour and claims no Python parity (lead ruling 9cb73fb7).
#[test]
fn g1_the_start_names_no_owner_process() -> Result<()> {
    let hub = quiet_hub()?;
    let (live, live_start) = live_process()?;
    let mut start = start_from(&hub, worker(live, live_start));
    start.input["terminal_context"] = json!({
        "parent_pid": OTHER_PID,
        "parent_create_time": CLI_START + 7,
    });
    let seen = Arc::new(OwnerSeen::default());
    let outcome = through_door_to(&hub, &seen, &start)?;
    assert_eq!(claim_refusal(&outcome), None, "the start is not refused");
    assert!(outcome.is_ok(), "the start is answered: {outcome:?}");
    let owners = seen.owners()?;
    assert_eq!(owners.len(), 1, "one rule pass ran: {outcome:?}");
    let [pid, birth, _] = &owners[0];
    assert_eq!((pid, birth), (&None, &None), "{outcome:?}");
    assert_eq!(registered(&hub)?, worker_entry(live, live_start)?);
    Ok(())
}

/// D2 (FAIL at RED on the code: RED refuses it as unverified). A thread that a live CLI pinned is
/// refused to the worker as a mismatch, with no registration (session_claimant.py:439-442).
#[test]
fn d2_a_live_cli_pin_refuses_the_worker() -> Result<()> {
    let hub = quiet_hub()?;
    let (pid, start) = live_process()?;
    pin_cli(&hub, pid, start)?;
    let outcome = through_door(&hub, &start_from(&hub, worker(OWNER_PID, CLI_START)))?;
    assert_eq!(claim_refusal(&outcome), Some("session_claimant_mismatch"));
    assert_eq!(registered(&hub)?, None, "nothing is registered");
    Ok(())
}

/// D3 (FAIL at RED on the code). A live row the thread was never registered for is refused to
/// the worker as a mismatch, with no registration (session_claimant.py:455-462).
#[test]
fn d3_a_live_row_never_registered_refuses_the_worker() -> Result<()> {
    let hub = thread_hub("terminal", "active")?;
    let outcome = through_door(&hub, &start_from(&hub, worker(OWNER_PID, CLI_START)))?;
    assert_eq!(claim_refusal(&outcome), Some("session_claimant_mismatch"));
    assert_eq!(registered(&hub)?, None, "nothing is registered");
    Ok(())
}

/// D3b (FAIL at RED on the code). A thread registered to another live worker is refused to this
/// one, and the registration stands (session_claimant.py:463-470).
#[test]
fn d3b_another_live_worker_keeps_the_thread() -> Result<()> {
    let hub = quiet_hub()?;
    let (pid, start) = live_process()?;
    seed_host(&hub, pid, start)?;
    let outcome = through_door(&hub, &start_from(&hub, worker(OWNER_PID, CLI_START)))?;
    assert_eq!(claim_refusal(&outcome), Some("session_claimant_mismatch"));
    assert_eq!(registered(&hub)?, worker_entry(pid, start)?);
    Ok(())
}

/// D3c (FAIL at RED). A start displaces a registered worker that is proven dead by pid and start
/// time (session_claimant.py:470, :497-498).
#[test]
fn d3c_a_start_displaces_a_dead_worker() -> Result<()> {
    let hub = quiet_hub()?;
    seed_host(&hub, OTHER_PID, CLI_START)?;
    let outcome = through_door(&hub, &start_from(&hub, worker(OWNER_PID, CLI_START)))?;
    assert_eq!(claim_refusal(&outcome), None, "the start is not refused");
    assert_eq!(registered(&hub)?, worker_entry(OWNER_PID, CLI_START)?);
    Ok(())
}

/// T5 (FAIL at RED: refused). A hook other than a start, against a dead registered worker, runs
/// with no write and no token (session_claimant.py:470-471; lead e16838fc).
#[test]
fn t5_a_non_start_against_a_dead_worker_writes_nothing_and_mints_nothing() -> Result<()> {
    let hub = quiet_hub()?;
    seed_host(&hub, OTHER_PID, CLI_START)?;
    let outcome = through_door(
        &hub,
        &codex_hook(&hub, "UserPromptSubmit", worker(OWNER_PID, CLI_START)),
    )?;
    assert_eq!(claim_refusal(&outcome), None, "the hook is not refused");
    let outcome = outcome.map_err(|error| anyhow::anyhow!("door refused: {error:?}"))?;
    assert_eq!(outcome.credential, None, "no token");
    assert_eq!(
        registered(&hub)?,
        worker_entry(OTHER_PID, CLI_START)?,
        "the dead worker's entry is neither replaced nor refreshed away"
    );
    Ok(())
}

/// T6 (PASS at RED, guard). A shared worker's hook from a node keeps today's refusal as
/// unverified (claim_hook: no local claimant, then cli_claim.rs), and registers nothing.
#[test]
fn t6_a_nodes_shared_worker_is_refused() -> Result<()> {
    let hub = quiet_hub()?;
    let mut start = start_from(&hub, worker(OWNER_PID, CLI_START));
    start.rescope(node()?);
    start.input["machine_id"] = json!(NODE);
    let outcome = through_door(&hub, &start)?;
    assert_eq!(claim_refusal(&outcome), Some("claimant_unverified"));
    assert_eq!(registered(&hub)?, None, "nothing is registered");
    Ok(())
}

/// A thread of the shared host, its session row, and the pane its TUI runs in.
struct Thread {
    id: &'static str,
    session: &'static str,
    pane: &'static str,
}

const FIRST: Thread = Thread {
    id: "019b5000-0000-7000-8000-00000000000a",
    session: "81818181-2222-4333-8444-555555555551",
    pane: "82828282-2222-4333-8444-555555555551",
};
const SECOND: Thread = Thread {
    id: "019b5000-0000-7000-8000-00000000000b",
    session: "81818181-2222-4333-8444-555555555552",
    pane: "82828282-2222-4333-8444-555555555552",
};

/// A directory whose `codex` is bash, which runs the file its first argument names. The kernel
/// then names each process `codex`, with a real Codex command line. No row starts Codex.
struct CodexDir(LaunchDir);

impl CodexDir {
    fn new() -> Result<Self> {
        let dir = launch_dir()?;
        link_signed_bash(&dir.path().join("codex"))?;
        for subcommand in ["app-server", "resume"] {
            let script = "echo $$\n/bin/sleep 120 &\necho $!\nwait\n";
            std::fs::write(dir.path().join(subcommand), script)?;
        }
        Ok(Self(dir))
    }

    fn socket(&self) -> String {
        format!("unix://{}/host.sock", self.0.path().display())
    }

    /// `codex` with `arguments`, in `pane` on a terminal of its own when it has one.
    fn launch(&self, arguments: &[&str], pane: Option<&str>) -> Result<Shell> {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", r#""$0" "$@" & wait"#])
            .arg(self.0.path().join("codex"))
            .args(arguments)
            .current_dir(self.0.path())
            .env_remove("GOBBY_TERMINAL_ID");
        if let Some(pane) = pane {
            command.env("GOBBY_TERMINAL_ID", pane);
        }
        Shell::launch(command, pane.is_some())
    }

    fn host(&self) -> Result<Shell> {
        self.launch(&["app-server", "--listen", &self.socket()], None)
    }

    /// The TUI that resumes `thread` on this directory's host, in the thread's pane.
    fn tui(&self, thread: &Thread) -> Result<Shell> {
        let arguments = ["resume", "--remote", &self.socket(), thread.id];
        self.launch(&arguments, Some(thread.pane))
    }
}

/// Stores `thread` as a live terminal row older than any TUI here, registered to `host`, with
/// `context` and its pane running `tui`.
fn seed_thread(hub: &Hub, thread: &Thread, host: Cli, tui: &Shell, context: &Value) -> Result<()> {
    hub.session(thread.session, thread.id, HUB, "codex", PROJECT)?;
    let mut client = connect_readwrite_without_grant(hub.database.url())?;
    client.execute(
        "UPDATE sessions SET session_type = 'terminal', status = 'active',
             created_at = now() - interval '1 hour', terminal_context = $1::text::jsonb
         WHERE id = $2::text::uuid",
        &[&context.to_string(), &thread.session],
    )?;
    client.execute(
        "INSERT INTO codex_thread_hosts (machine_id, external_id, host_pid, host_create_time)
         VALUES ($1, $2, $3, $4)",
        &[&HUB, &thread.id, &i32::try_from(host.pid)?, &host.birth],
    )?;
    live_pane(hub, thread.pane, tui, None)
}

/// A hook of `thread` from a child of the shared host, whose body carries `context`.
fn thread_hook(
    hub: &Hub,
    thread: &Thread,
    hook_type: &'static str,
    host: Cli,
    context: &Value,
) -> Delivery {
    let input = json!({
        "session_id": thread.id,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": hook_type,
        "source": "resume",
        "prompt": "go on",
        "reason": "other",
        "terminal_context": context,
    });
    let claimant = PeerClaimant::SharedHost {
        parent_pid: host.pid,
        start: host.start(),
    };
    let peer = VerifiedSocketPeer::new(super::HOOK_PID, host.start(), Some(claimant));
    Delivery::claude(hook_type, EpochScope::Local, input)
        .source("codex")
        .header(thread.session)
        .hub_key()
        .peer(Some(peer))
}

/// Sends `thread`'s resume and then its first prompt, both of which the door admits.
fn resume_and_prompt(hub: &Hub, thread: &Thread, host: Cli, context: &Value) -> Result<()> {
    for hook_type in ["SessionStart", "UserPromptSubmit"] {
        through_door(hub, &thread_hook(hub, thread, hook_type, host, context))?
            .map_err(|error| anyhow::anyhow!("{hook_type} refused: {error:?}"))?;
    }
    Ok(())
}

/// The status and terminal context stored for `thread`.
fn stored(hub: &Hub, thread: &Thread) -> Result<(String, Value)> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT status, terminal_context FROM sessions WHERE id = $1::text::uuid",
        &[&thread.session],
    )?;
    Ok((row.get(0), row.get(1)))
}

/// The session `thread`'s pane is bound to.
fn pane_holder(hub: &Hub, thread: &Thread) -> Result<Option<String>> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT session_id::text FROM terminals WHERE id = $1::text::uuid",
        &[&thread.pane],
    )?;
    Ok(row.get(0))
}

/// R1 of plan 27203 (FAIL at RED on the first recorded pid). Two threads on one host, each
/// resumed by its own TUI, record that TUI and bind its pane. The second thread's hooks change
/// neither the first thread's row nor its pane.
#[test]
fn two_threads_on_one_host_bind_their_own_panes() -> Result<()> {
    let codex = CodexDir::new()?;
    let host = codex.host()?;
    let hub = Hub::new(Some(HUB))?;
    ensure_capability_signing_key(&hub.home)?;
    let seats = [(FIRST, codex.tui(&FIRST)?), (SECOND, codex.tui(&SECOND)?)];
    for (thread, tui) in &seats {
        seed_thread(&hub, thread, host.cli, tui, &json!({}))?;
    }

    for (thread, tui) in &seats {
        resume_and_prompt(&hub, thread, host.cli, &json!({}))?;
        let recorded = stored(&hub, thread)?.1;
        assert_eq!(recorded["parent_pid"], json!(tui.cli.pid), "{}", thread.id);
        let holder = pane_holder(&hub, thread)?;
        assert_eq!(holder.as_deref(), Some(thread.session), "{}", thread.id);
    }
    let first = stored(&hub, &FIRST)?.1;
    assert_eq!(first["parent_pid"], json!(seats[0].1.cli.pid));
    assert_eq!(pane_holder(&hub, &FIRST)?.as_deref(), Some(FIRST.session));
    Ok(())
}

/// R5 of plan 27203 (FAIL at RED on the stored pid). A proven seat replaces every process key
/// the worker's hook carries, the terminal id inherited from its environment included. The
/// stored birth is the one the kernel gives the TUI, whatever birth the body names.
#[test]
fn a_proven_seat_replaces_the_workers_identity() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, tui) = (codex.host()?, codex.tui(&FIRST)?);
    for birth in [host.cli.birth, tui.cli.birth] {
        let hub = Hub::new(Some(HUB))?;
        ensure_capability_signing_key(&hub.home)?;
        seed_thread(&hub, &FIRST, host.cli, &tui, &json!({}))?;
        let inherited = json!({
            "parent_create_time": birth,
            "parent_name": "worker",
            "tty": "worker-tty",
            "term_program": "worker-term",
            "gobby_terminal_id": SECOND.pane,
            "gobby_pane_ref": "worker-pane",
        });
        resume_and_prompt(&hub, &FIRST, host.cli, &inherited)?;

        let recorded = stored(&hub, &FIRST)?.1;
        assert_eq!(recorded["parent_pid"], json!(tui.cli.pid));
        assert_eq!(recorded["parent_create_time"], json!(tui.cli.birth));
        for key in [
            "parent_name",
            "tty",
            "term_program",
            "gobby_terminal_id",
            "gobby_pane_ref",
        ] {
            assert_ne!(recorded.get(key), inherited.get(key), "{key}");
        }
    }
    Ok(())
}

/// R6 of plan 27203 (PASS at RED, guard). An end from the worker names no TUI. It stays an
/// outsider to a thread whose recorded TUI still runs, so no rule pass runs and the row stands.
#[test]
fn an_end_from_the_worker_names_no_tui() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, tui) = (codex.host()?, codex.tui(&FIRST)?);
    let hub = Hub::new(Some(HUB))?;
    let seat = json!({"parent_pid": tui.cli.pid, "parent_create_time": tui.cli.birth});
    seed_thread(&hub, &FIRST, host.cli, &tui, &seat)?;
    let before = stored(&hub, &FIRST)?;

    let seen = Arc::new(OwnerSeen::default());
    let end = thread_hook(&hub, &FIRST, "SessionEnd", host.cli, &json!({}));
    let outcome = through_door_to(&hub, &seen, &end)?;

    assert!(outcome.is_ok(), "the end is answered: {outcome:?}");
    assert_eq!(seen.owners()?, Vec::<Owner>::new(), "no rule pass runs");
    assert_eq!(stored(&hub, &FIRST)?, before, "the row is unchanged");
    Ok(())
}

/// J3 of #27262 (PASS at RED, guard). An ended thread's row records the TUI that now names this
/// thread. A body that names that row as its own session does not hide it, so nothing is bound.
#[test]
fn a_body_that_names_another_owner_hides_no_owner() -> Result<()> {
    let codex = CodexDir::new()?;
    let (host, tui) = (codex.host()?, codex.tui(&FIRST)?);
    let hub = Hub::new(Some(HUB))?;
    ensure_capability_signing_key(&hub.home)?;
    seed_thread(&hub, &FIRST, host.cli, &tui, &json!({}))?;
    let seat = json!({"parent_pid": tui.cli.pid, "parent_create_time": tui.cli.birth});
    seed_thread(&hub, &SECOND, host.cli, &tui, &seat)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET status = 'expired' WHERE id = $1::text::uuid",
        &[&SECOND.session],
    )?;

    let named = json!({"gobby_session_id": SECOND.session});
    resume_and_prompt(&hub, &FIRST, host.cli, &named)?;

    assert_eq!(stored(&hub, &FIRST)?.1.get("parent_pid"), None);
    assert_eq!(pane_holder(&hub, &FIRST)?, None);
    Ok(())
}
