//! RED 5151 door rows for the Codex shared worker (session_claimant.py:330-343, :411-516).
//!
//! A shared app-server worker's child sends the hooks of each thread the worker runs. The door
//! registers a thread to that worker on its start and refuses the child only where Python does.
//! The worker is the kernel-verified peer's parent, never anything the payload names.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use gobby_core::admission::{PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::capability_signing_key::ensure_capability_signing_key;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::process_identity::process_birth_identity;
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterOutcome};
use serde_json::json;

use super::super::{
    Built, Delivery, EXTERNAL, HUB, Hub, NODE, PROJECT, Parts, Recorder, RuleDriver, SESSION,
    allow, binding, codex_port, node, run,
};
use super::{CLI_START, OTHER_PID, OWNER_PID, OwnerSeen};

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
