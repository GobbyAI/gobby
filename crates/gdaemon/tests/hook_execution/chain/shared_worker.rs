//! RED 5151 door rows for the Codex shared worker (session_claimant.py:330-343, :411-516).
//!
//! A shared app-server worker's child sends the hooks of each thread the worker runs. The door
//! registers a thread to that worker on its start and refuses the child only where Python does.
//! The worker is the kernel-verified peer's parent, never anything the payload names.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use gobby_core::admission::{PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::capability_signing_key::ensure_capability_signing_key;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::process_identity::process_birth_identity;
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterOutcome};
use gobby_test_support::signed_bash::{LaunchDir, launch_dir, link_signed_bash};
use serde_json::{Value, json};

use super::super::lanes::session_start::admission::{
    cleared_thread, start_hub, thread as stored_thread,
};
use super::super::proven_pane::{Cli, Shell, live_pane};
use super::super::{
    Built, CodexObservationsPort, Delivery, EXTERNAL, HUB, Hub, Logs, NODE, PROJECT, Parts,
    Recorder, RuleDriver, SESSION, allow, binding, codex_port, node, run,
};
use super::{CLI_START, OTHER_PID, OWNER_PID, Owner, OwnerSeen};

#[path = "shared_worker/window_notice.rs"]
mod window_notice;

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
struct CodexDir {
    dir: LaunchDir,
    /// The directory every process here runs in.
    cwd: PathBuf,
}

impl CodexDir {
    fn new() -> Result<Self> {
        let dir = launch_dir()?;
        let cwd = dir.path().to_path_buf();
        Self::running_in(dir, cwd)
    }

    /// Processes that run in the hub's project, the only directory a `/clear` there looks in.
    fn in_project(hub: &Hub) -> Result<Self> {
        Self::running_in(launch_dir()?, PathBuf::from(&hub.project_dir))
    }

    fn running_in(dir: LaunchDir, cwd: PathBuf) -> Result<Self> {
        link_signed_bash(&dir.path().join("codex"))?;
        for subcommand in ["app-server", "resume"] {
            let script = "echo $$\n/bin/sleep 120 &\necho $!\nwait\n";
            std::fs::write(cwd.join(subcommand), script)?;
        }
        Ok(Self { dir, cwd })
    }

    fn socket(&self) -> String {
        format!("unix://{}/host.sock", self.dir.path().display())
    }

    /// `codex` with `arguments`, in `pane` on a terminal of its own when it has one.
    fn launch(&self, arguments: &[&str], pane: Option<&str>) -> Result<Shell> {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", r#""$0" "$@" & wait"#])
            .arg(self.dir.path().join("codex"))
            .args(arguments)
            .current_dir(&self.cwd)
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
    from_host(hook_type, input, host).header(thread.session)
}

/// A hook whose process is a child of the shared host.
fn from_host(hook_type: &'static str, input: Value, host: Cli) -> Delivery {
    let claimant = PeerClaimant::SharedHost {
        parent_pid: host.pid,
        start: host.start(),
    };
    let peer = VerifiedSocketPeer::new(super::HOOK_PID, host.start(), Some(claimant));
    Delivery::claude(hook_type, EpochScope::Local, input)
        .source("codex")
        .hub_key()
        .peer(Some(peer))
}

/// Sends the start of a new thread that a `/clear` on the shared host made, and nothing after it.
/// Returns the terminal context its row then stores.
fn clear(hub: &Hub, host: Cli) -> Result<Value> {
    let port = codex_port(&Arc::default());
    clear_with(hub, host, cleared_thread(hub)?, &hub.project_dir, port)
}

/// [`clear`] in `cwd` to the thread `id`, through a door whose Codex observations come from
/// `port`. The door asks for them after it has decided the thread's seat and before the start lane
/// proves the predecessor.
fn clear_with(
    hub: &Hub,
    host: Cli,
    (id, rollout): (String, PathBuf),
    cwd: &str,
    port: CodexObservationsPort,
) -> Result<Value> {
    let input = json!({
        "session_id": id,
        "transcript_path": rollout,
        "cwd": cwd,
        "machine_id": HUB,
        "hook_event_name": "SessionStart",
        "source": "clear",
        "terminal_context": {},
    });
    let parts = Parts {
        codex: Some(port),
        ..Parts::with(&Recorder::new(allow))
    };
    run(
        &binding(hub, parts),
        &from_host("SessionStart", input, host),
    )?
    .map_err(|error| anyhow::anyhow!("the clear's start was refused: {error:?}"))?;
    let row = stored_thread(hub, &id)?.context("the clear's start stores its row")?;
    Ok(row["terminal_context"].clone())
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

fn set_status(hub: &Hub, thread: &Thread, status: &str) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET status = $1 WHERE id = $2::text::uuid",
        &[&status, &thread.session],
    )?;
    Ok(())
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

/// M2a and K2 of #27262 (FAIL at RED on the first clear). The start of a cleared thread alone
/// records the TUI of the thread it replaced. So does the next clear in that TUI: the rows of
/// threads that ended there still record it, and they are history.
#[test]
fn each_clear_in_one_tui_records_that_tui() -> Result<()> {
    let hub = start_hub()?;
    ensure_capability_signing_key(&hub.home)?;
    let codex = CodexDir::in_project(&hub)?;
    let (host, tui) = (codex.host()?, codex.tui(&FIRST)?);
    let seat = json!({"parent_pid": tui.cli.pid, "parent_create_time": tui.cli.birth});
    seed_thread(&hub, &SECOND, host.cli, &tui, &seat)?;
    set_status(&hub, &SECOND, "deleted")?;
    seed_thread(&hub, &FIRST, host.cli, &tui, &seat)?;

    for number in ["first", "second"] {
        let recorded = clear(&hub, host.cli)?;
        assert_eq!(recorded["parent_pid"], json!(tui.cli.pid), "{number}");
        let birth = &recorded["parent_create_time"];
        assert_eq!(birth, &json!(tui.cli.birth), "{number}");
        assert_eq!(stored(&hub, &FIRST)?.0, "expired", "{number}");
    }
    Ok(())
}

/// #27203, the cause of a cleared session that stays active. The seat is decided on one look at
/// the process table, the predecessor on a second one. A window that opens on the new thread
/// between the two must not part them: the clear that records the TUI also ends the session that
/// held it.
#[test]
fn a_window_that_opens_during_a_clear_leaves_no_session_behind() -> Result<()> {
    let hub = start_hub()?;
    ensure_capability_signing_key(&hub.home)?;
    let codex = Arc::new(CodexDir::in_project(&hub)?);
    let (host, tui) = (codex.host()?, codex.tui(&FIRST)?);
    let seat = json!({"parent_pid": tui.cli.pid, "parent_create_time": tui.cli.birth});
    seed_thread(&hub, &FIRST, host.cli, &tui, &seat)?;

    let (id, rollout) = cleared_thread(&hub)?;
    let opened: Arc<Mutex<Option<Shell>>> = Arc::default();
    let CodexObservationsPort(build) = codex_port(&Arc::default());
    let port = {
        let (codex, opened, id) = (Arc::clone(&codex), Arc::clone(&opened), id.clone());
        CodexObservationsPort(Arc::new(move |scope, hub, row, limits| {
            let mut opened = opened.lock().expect("the second window");
            if opened.is_none() {
                let arguments = ["resume", "--remote", &codex.socket(), &id];
                let window = codex.launch(&arguments, Some(SECOND.pane));
                *opened = Some(window.expect("the second window starts"));
            }
            build(scope, hub, row, limits)
        }))
    };
    let recorded = clear_with(&hub, host.cli, (id, rollout), &hub.project_dir, port)?;

    assert!(opened.lock().expect("the second window").is_some());
    assert_eq!(recorded["parent_pid"], json!(tui.cli.pid));
    assert_eq!(stored(&hub, &FIRST)?.0, "expired");
    Ok(())
}

/// A clear that ends no session is answered all the same, leaves the old session as it was, and
/// says why in one warning that names no path and no thread. A directory that is gone voids the
/// process capture; a pid no TUI has leaves the capture without a predecessor.
#[test]
fn a_clear_that_ends_no_session_says_why_once() -> Result<()> {
    for (void, why) in [
        (true, "its process capture is void"),
        (false, "no predecessor matches its window"),
    ] {
        let hub = start_hub()?;
        ensure_capability_signing_key(&hub.home)?;
        let codex = CodexDir::in_project(&hub)?;
        let (host, tui) = (codex.host()?, codex.tui(&FIRST)?);
        let pid = if void { tui.cli.pid } else { OTHER_PID };
        let seat = json!({"parent_pid": pid, "parent_create_time": tui.cli.birth});
        seed_thread(&hub, &FIRST, host.cli, &tui, &seat)?;
        let before = stored(&hub, &FIRST)?;
        let cwd = if void {
            format!("{}/gone", hub.project_dir)
        } else {
            hub.project_dir.clone()
        };
        let (id, rollout) = cleared_thread(&hub)?;

        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let port = codex_port(&Arc::default());
        let recorded = tracing::subscriber::with_default(subscriber, || {
            clear_with(&hub, host.cli, (id.clone(), rollout), &cwd, port)
        })?;

        assert_ne!(recorded["parent_pid"], json!(tui.cli.pid), "{why}");
        assert_eq!(stored(&hub, &FIRST)?, before, "{why}");
        let lines = logs.lines().into_iter();
        let warned: Vec<_> = lines
            .filter(|line| line.contains("A clear ends no session"))
            .collect();
        assert_eq!(warned.len(), 1, "{why}: {warned:?}");
        assert!(warned[0].contains(why), "{warned:?}");
        assert!(!warned[0].contains(&hub.project_dir) && !warned[0].contains(&id));
    }
    Ok(())
}

/// K2 of #27262 (PASS at RED, guard; `each_clear_in_one_tui_records_that_tui` is the control).
/// A clear proves no seat when a second row may still hold the TUI: one that is live, one in a
/// status the predecessor search skips, or an ended one whose recorded birth is missing.
#[test]
fn a_clear_never_takes_a_tui_a_second_row_may_hold() -> Result<()> {
    for (first, second, birth_recorded) in [
        ("active", "active", true),
        ("expired", "interrupted", true),
        ("active", "expired", false),
    ] {
        let case = format!("{first}, {second}, birth recorded: {birth_recorded}");
        let hub = start_hub()?;
        ensure_capability_signing_key(&hub.home)?;
        let codex = CodexDir::in_project(&hub)?;
        let (host, tui) = (codex.host()?, codex.tui(&FIRST)?);
        let seat = json!({"parent_pid": tui.cli.pid, "parent_create_time": tui.cli.birth});
        let other = if birth_recorded {
            seat.clone()
        } else {
            json!({"parent_pid": tui.cli.pid})
        };
        seed_thread(&hub, &FIRST, host.cli, &tui, &seat)?;
        set_status(&hub, &FIRST, first)?;
        seed_thread(&hub, &SECOND, host.cli, &tui, &other)?;
        set_status(&hub, &SECOND, second)?;
        let before = (stored(&hub, &FIRST)?, stored(&hub, &SECOND)?);

        let recorded = clear(&hub, host.cli)?;

        assert_eq!(recorded.get("parent_pid"), None, "{case}");
        let after = (stored(&hub, &FIRST)?, stored(&hub, &SECOND)?);
        assert_eq!(after, before, "{case}");
    }
    Ok(())
}

/// The gap of #27262 (PASS at RED, where nothing records a seat;
/// `each_clear_in_one_tui_records_that_tui` is the control). An ended row that holds the TUI's
/// pid and a birth that is no number may record this TUI, so the clear proves no seat. The start
/// is still admitted, so no failed cast refused it.
#[test]
fn a_clear_never_takes_a_tui_whose_other_row_has_an_unreadable_birth() -> Result<()> {
    let hub = start_hub()?;
    ensure_capability_signing_key(&hub.home)?;
    let codex = CodexDir::in_project(&hub)?;
    let (host, tui) = (codex.host()?, codex.tui(&FIRST)?);
    let seat = json!({"parent_pid": tui.cli.pid, "parent_create_time": tui.cli.birth});
    seed_thread(&hub, &FIRST, host.cli, &tui, &seat)?;
    let unreadable = json!({"parent_pid": tui.cli.pid, "parent_create_time": "not a number"});
    seed_thread(&hub, &SECOND, host.cli, &tui, &unreadable)?;
    set_status(&hub, &SECOND, "expired")?;
    let before = (stored(&hub, &FIRST)?, stored(&hub, &SECOND)?);

    let recorded = clear(&hub, host.cli)?;

    assert_eq!(recorded.get("parent_pid"), None);
    assert_eq!((stored(&hub, &FIRST)?, stored(&hub, &SECOND)?), before);
    Ok(())
}

/// M2b of #27262 (PASS at RED, guard). A prompt whose thread is named by a TUI other than the
/// live one its row records moves nothing: the stored seat and both panes stay as they are.
#[test]
fn a_prompt_named_by_another_tui_moves_nothing() -> Result<()> {
    let codex = CodexDir::new()?;
    let host = codex.host()?;
    let hub = Hub::new(Some(HUB))?;
    ensure_capability_signing_key(&hub.home)?;
    // The recorded TUI resumed another thread before it showed this one.
    let (recorded, named) = (codex.tui(&SECOND)?, codex.tui(&FIRST)?);
    let seat = json!({
        "parent_pid": recorded.cli.pid,
        "parent_create_time": recorded.cli.birth,
        "gobby_terminal_id": SECOND.pane,
    });
    seed_thread(&hub, &FIRST, host.cli, &named, &seat)?;
    live_pane(&hub, SECOND.pane, &recorded, Some(FIRST.session))?;

    let prompt = thread_hook(&hub, &FIRST, "UserPromptSubmit", host.cli, &json!({}));
    let outcome = through_door(&hub, &prompt)?;

    assert!(outcome.is_ok(), "the prompt is answered: {outcome:?}");
    let context = stored(&hub, &FIRST)?.1;
    for key in ["parent_pid", "parent_create_time", "gobby_terminal_id"] {
        assert_eq!(context[key], seat[key], "{key}");
    }
    assert_eq!(pane_holder(&hub, &FIRST)?, None);
    assert_eq!(pane_holder(&hub, &SECOND)?.as_deref(), Some(FIRST.session));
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
